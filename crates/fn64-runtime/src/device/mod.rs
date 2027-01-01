//! Deterministic RCP device clock and shared MI interrupt fabric.
//!
//! Both raw KSEG1 register access and libultra shims must drive the same state
//! machine. PI, AI, SI, VI, SP DMA, and HLE SP/DP completion all enter one ordered
//! guest-cycle heap; each completion commits device state and the shared MI
//! source before emitting an OS-facing notification.
//!
//! Provenance: the public libultra `osPiRawStartDma` manual defines the raw PI
//! service and its single-transfer restriction; N64 Programming Manual
//! Chapter 27, "EPI Manager / Description of Handler", defines the two PI
//! domains and their latency/page/pulse/release parameters; the public
//! `rcp.h` register definitions provide register addresses and field widths.
//! Programming Manual Chapter 30 defines `VI_CURRENT` as the sampled
//! half-line, mode/framebuffer changes as V-blank-latched state, and the
//! VI-manager notification boundary. Those sources do not give every exact
//! device completion-cycle formula, so timing policies stay explicit. SP
//! memory, register, alignment, double-buffering, and transfer-shape semantics
//! come from the public SGI *Nintendo 64 RSP Programmer's Guide*, chapter 4,
//! tables 4-1 through 4-7 and the "DMA" section. Its documented 6-12-cycle
//! setup range depends on contention this runtime does not yet model; the
//! deterministic policy here uses eight setup cycles plus one cycle per
//! 64-bit beat and does not claim bus-cycle accuracy.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;

use crate::mmio::{AI_STATUS_BUSY, AI_STATUS_ENABLED, AI_STATUS_FULL};
use crate::rdram::RdramAddr;
use crate::rom::{DmaCompletion, DmaMemory, PiDeviceAddress, PiDma, PiDmaError, RomStorage};
use crate::rsp::{RspMemAddr, RspMemory, RspMemoryBank, RspMemoryError, RSP_MEMORY_BANK_SIZE};
use crate::trace::DmaDirection;
use crate::tv::{TvType, CPU_CLOCK_HZ};

pub const PI_STATUS_DMA_BUSY: u32 = 1;
pub const PI_STATUS_IO_BUSY: u32 = 1 << 1;
pub const PI_STATUS_ERROR: u32 = 1 << 2;
pub const PI_STATUS_INTERRUPT: u32 = 1 << 3;

pub const DPC_STATUS_XBUS_DMEM_DMA: u32 = 1;
pub const DPC_STATUS_FREEZE: u32 = 1 << 1;
pub const DPC_STATUS_FLUSH: u32 = 1 << 2;
const DPC_STATUS_START_GCLK: u32 = 1 << 3;
const DPC_STATUS_PIPE_BUSY: u32 = 1 << 5;
const DPC_STATUS_RUNNING: u32 = DPC_STATUS_START_GCLK | DPC_STATUS_PIPE_BUSY;
const DPC_STATUS_CBUF_READY: u32 = 1 << 7;
pub const DPC_STATUS_CMD_BUSY: u32 = 1 << 6;
pub const DPC_STATUS_DMA_BUSY: u32 = 1 << 8;
pub const DPC_STATUS_END_VALID: u32 = 1 << 9;
pub const DPC_STATUS_START_VALID: u32 = 1 << 10;

// DPC STATUS counter-clear commands (bits 6..9 of a STATUS write). Each clears
// exactly one of the four performance counters without touching STATUS mode
// bits or the other counters.
pub const DPC_STATUS_CLEAR_TMEM_COUNTER_COMMAND: u32 = 1 << 6;
pub const DPC_STATUS_CLEAR_PIPE_COUNTER_COMMAND: u32 = 1 << 7;
pub const DPC_STATUS_CLEAR_CMD_COUNTER_COMMAND: u32 = 1 << 8;
pub const DPC_STATUS_CLEAR_CLOCK_COUNTER_COMMAND: u32 = 1 << 9;

pub const AI_DRAM_ADDR_MASK: u32 = 0x00ff_fff8;
pub const AI_DMA_CARRY_PAGE_BYTES: u32 = 0x2000;
pub const AI_DMA_CARRY_PAGE_MASK: u32 = AI_DMA_CARRY_PAGE_BYTES - 1;
pub const AI_LEN_MASK: u32 = 0x0003_fff8;
const AI_DRAM_DOMAIN_END: u32 = 0x0100_0000;
const AI_DACRATE_MASK: u32 = 0x0000_3fff;
const AI_BITRATE_MASK: u32 = 0x0000_000f;
const DPC_ADDR_MASK: u32 = 0x00ff_fff8;
const DPC_COUNTER_MASK: u32 = 0x00ff_ffff;

const MI_INTR_REG: MmioAddr = MmioAddr::new(0xA430_0008);
const MI_INTR_MASK_REG: MmioAddr = MmioAddr::new(0xA430_000C);
const DPC_START_REG: MmioAddr = MmioAddr::new(0xA410_0000);
const DPC_END_REG: MmioAddr = MmioAddr::new(0xA410_0004);
const DPC_CURRENT_REG: MmioAddr = MmioAddr::new(0xA410_0008);
const DPC_STATUS_REG: MmioAddr = MmioAddr::new(0xA410_000C);
const DPC_CLOCK_REG: MmioAddr = MmioAddr::new(0xA410_0010);
const DPC_BUFBUSY_REG: MmioAddr = MmioAddr::new(0xA410_0014);
const DPC_PIPEBUSY_REG: MmioAddr = MmioAddr::new(0xA410_0018);
const DPC_TMEM_REG: MmioAddr = MmioAddr::new(0xA410_001C);
const DPS_TBIST_REG: MmioAddr = MmioAddr::new(0xA420_0000);
const DPS_TEST_MODE_REG: MmioAddr = MmioAddr::new(0xA420_0004);
const DPS_BUFTEST_ADDR_REG: MmioAddr = MmioAddr::new(0xA420_0008);
const DPS_BUFTEST_DATA_REG: MmioAddr = MmioAddr::new(0xA420_000C);
const VI_STATUS_REG: MmioAddr = MmioAddr::new(0xA440_0000);
const VI_ORIGIN_REG: MmioAddr = MmioAddr::new(0xA440_0004);
const VI_INTR_REG: MmioAddr = MmioAddr::new(0xA440_000C);
const VI_CURRENT_REG: MmioAddr = MmioAddr::new(0xA440_0010);
const VI_V_SYNC_REG: MmioAddr = MmioAddr::new(0xA440_0018);
const VI_H_SYNC_REG: MmioAddr = MmioAddr::new(0xA440_001C);
const VI_Y_SCALE_REG: MmioAddr = MmioAddr::new(0xA440_0034);
const VI_TEST_ADDR_REG: MmioAddr = MmioAddr::new(0xA440_0038);
const VI_STAGED_DATA_REG: MmioAddr = MmioAddr::new(0xA440_003C);
const AI_DRAM_ADDR_REG: MmioAddr = MmioAddr::new(0xA450_0000);
const AI_LEN_REG: MmioAddr = MmioAddr::new(0xA450_0004);
const AI_CONTROL_REG: MmioAddr = MmioAddr::new(0xA450_0008);
const AI_STATUS_REG: MmioAddr = MmioAddr::new(0xA450_000C);
const AI_DACRATE_REG: MmioAddr = MmioAddr::new(0xA450_0010);
const AI_BITRATE_REG: MmioAddr = MmioAddr::new(0xA450_0014);
const SI_DRAM_ADDR_REG: MmioAddr = MmioAddr::new(0xA480_0000);
const SI_PIF_ADDR_RD64B_REG: MmioAddr = MmioAddr::new(0xA480_0004);
const SI_PIF_ADDR_WR4B_REG: MmioAddr = MmioAddr::new(0xA480_0008);
const SI_PIF_ADDR_WR64B_REG: MmioAddr = MmioAddr::new(0xA480_0010);
const SI_PIF_ADDR_RD4B_REG: MmioAddr = MmioAddr::new(0xA480_0014);
const SI_STATUS_REG: MmioAddr = MmioAddr::new(0xA480_0018);
const PI_DRAM_ADDR_REG: MmioAddr = MmioAddr::new(0xA460_0000);
const PI_CART_ADDR_REG: MmioAddr = MmioAddr::new(0xA460_0004);
const PI_RD_LEN_REG: MmioAddr = MmioAddr::new(0xA460_0008);
const PI_WR_LEN_REG: MmioAddr = MmioAddr::new(0xA460_000C);
const PI_STATUS_REG: MmioAddr = MmioAddr::new(0xA460_0010);
const PI_DOM1_LAT_REG: MmioAddr = MmioAddr::new(0xA460_0014);
const PI_DOM1_PWD_REG: MmioAddr = MmioAddr::new(0xA460_0018);
const PI_DOM1_PGS_REG: MmioAddr = MmioAddr::new(0xA460_001C);
const PI_DOM1_RLS_REG: MmioAddr = MmioAddr::new(0xA460_0020);
const PI_DOM2_LAT_REG: MmioAddr = MmioAddr::new(0xA460_0024);
const PI_DOM2_PWD_REG: MmioAddr = MmioAddr::new(0xA460_0028);
const PI_DOM2_PGS_REG: MmioAddr = MmioAddr::new(0xA460_002C);
const PI_DOM2_RLS_REG: MmioAddr = MmioAddr::new(0xA460_0030);
const PI_BUS_DATA_REG: MmioAddr = MmioAddr::new(0xA460_0034);
const PI_BUS_DATA_ALIAS_REG: MmioAddr = MmioAddr::new(0xA460_0038);
const PI_DOM1_ADDR2_START: u32 = 0x1000_0000;
const PI_DOM1_ADDR2_END: u32 = 0x1FC0_0000;
const PI_DOM2_ADDR2_START: u32 = 0x0800_0000;
const PI_DOM2_ADDR2_END: u32 = 0x1000_0000;
const PI_DOM1_ADDR3_LAST: u32 = u32::MAX;
const SP_DMEM_START: u32 = 0xA400_0000;
const SP_IMEM_END: u32 = 0xA400_2000;
const SP_MEM_ADDR_REG: MmioAddr = MmioAddr::new(0xA404_0000);
const SP_DRAM_ADDR_REG: MmioAddr = MmioAddr::new(0xA404_0004);
const SP_RD_LEN_REG: MmioAddr = MmioAddr::new(0xA404_0008);
const SP_WR_LEN_REG: MmioAddr = MmioAddr::new(0xA404_000C);
const SP_STATUS_REG: MmioAddr = MmioAddr::new(0xA404_0010);
const SP_DMA_FULL_REG: MmioAddr = MmioAddr::new(0xA404_0014);
const SP_DMA_BUSY_REG: MmioAddr = MmioAddr::new(0xA404_0018);
const SP_SEMAPHORE_REG: MmioAddr = MmioAddr::new(0xA404_001C);
const SP_PC_REG: MmioAddr = MmioAddr::new(0xA408_0000);
const SP_IBIST_REG: MmioAddr = MmioAddr::new(0xA408_0004);

pub const SP_STATUS_HALT: u32 = 1;
pub const SP_STATUS_BROKE: u32 = 1 << 1;
pub const SP_STATUS_DMA_BUSY: u32 = 1 << 2;
pub const SP_STATUS_DMA_FULL: u32 = 1 << 3;
pub const SP_STATUS_SINGLE_STEP: u32 = 1 << 5;
pub const SP_STATUS_INTERRUPT_ON_BREAK: u32 = 1 << 6;
pub const SP_STATUS_SIGNAL_0: u32 = 1 << 7;
pub const SP_STATUS_SIGNAL_1: u32 = 1 << 8;
/// Public RSP task protocol alias: SIG0 is the CPU's asynchronous yield request.
pub const SP_STATUS_YIELD: u32 = SP_STATUS_SIGNAL_0;
/// Public RSP task protocol alias: SIG1 says the microcode saved resumable state.
pub const SP_STATUS_YIELDED: u32 = SP_STATUS_SIGNAL_1;

/// SP status-register commands from the public `rcp.h` register contract.
pub const SP_CLR_HALT: u32 = 1 << 0;
pub const SP_SET_HALT: u32 = 1 << 1;
pub const SP_CLR_INTR: u32 = 1 << 3;
pub const SP_SET_INTR: u32 = 1 << 4;
pub const SP_CLR_YIELD: u32 = 1 << 9;
pub const SP_SET_YIELD: u32 = 1 << 10;
pub const SP_CLR_YIELDED: u32 = 1 << 11;
pub const SP_SET_YIELDED: u32 = 1 << 12;

pub const SP_STATUS_SIGNALS: u32 = 0xff << 7;
pub const SP_SIGNAL_COMMANDS: u32 = 0xffff << 9;
pub const SP_INTR_COMMANDS: u32 = SP_CLR_INTR | SP_SET_INTR;
pub const SP_DEFERRED_STATUS_COMMANDS: u32 = SP_SIGNAL_COMMANDS | SP_INTR_COMMANDS;

/// Decoded effect of a mutually-exclusive clear/set command bit pair.
///
/// On N64 `SP_STATUS`, setting both the clear and set bits of the same pair is
/// a hardware no-op. That holds for HALT, INTR, SSTEP, INTBREAK and every
/// signal (nemu64-test `registers.rs`; ares `n64/rsp/io.cpp`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExclusiveClearSetCommand {
    Clear,
    Set,
}

/// Decode a mutually-exclusive clear/set command bit pair. Returns `None` when
/// neither bit is set or when both bits are set simultaneously.
pub const fn decode_exclusive_clear_set(
    command: u32,
    clear_mask: u32,
    set_mask: u32,
) -> Option<ExclusiveClearSetCommand> {
    match (command & clear_mask != 0, command & set_mask != 0) {
        (true, false) => Some(ExclusiveClearSetCommand::Clear),
        (false, true) => Some(ExclusiveClearSetCommand::Set),
        _ => None,
    }
}

/// Returns true when an `SP_STATUS` command effectively requests `SET_HALT`
/// (`SP_SET_HALT` without `SP_CLR_HALT`).
pub const fn sp_status_command_sets_halt(command: u32) -> bool {
    matches!(
        decode_exclusive_clear_set(command, SP_CLR_HALT, SP_SET_HALT),
        Some(ExclusiveClearSetCommand::Set)
    )
}

/// Apply an `SP_STATUS` command to every status bit that a plain clear/set pair
/// owns: SSTEP, INTBREAK and the eight signals. HALT, BROKE and MI's SP
/// interrupt have effects beyond their bit and stay with the caller.
pub fn apply_sp_status_flag_commands(status: &mut u32, command: u32) {
    let signals = (0..8).map(|signal| (9 + 2 * signal, SP_STATUS_SIGNAL_0 << signal));
    for (clear_bit, flag) in [
        (5, SP_STATUS_SINGLE_STEP),
        (7, SP_STATUS_INTERRUPT_ON_BREAK),
    ]
    .into_iter()
    .chain(signals)
    {
        match decode_exclusive_clear_set(command, 1 << clear_bit, 2 << clear_bit) {
            Some(ExclusiveClearSetCommand::Clear) => *status &= !flag,
            Some(ExclusiveClearSetCommand::Set) => *status |= flag,
            None => {}
        }
    }
}

/// One SP_STATUS signal command at a cumulative master-cycle offset from kick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpSignalWrite {
    pub offset: Cycles,
    pub command: u32,
}

fn apply_device_clear_set_pair(
    state: &mut u32,
    command: u32,
    clear_command_bit: u32,
    set_command_bit: u32,
    state_mask: u32,
) {
    if command & (1 << clear_command_bit) != 0 {
        *state &= !state_mask;
    }
    if command & (1 << set_command_bit) != 0 {
        *state |= state_mask;
    }
}

/// A renderer join can start the pipeline after the RSP took its snapshot.
/// FullSync can clear it while an RSP poll sleeps. Refresh both transitions
/// from the fabric without overwriting the RSP's modes or START latch.
pub fn sync_dpc_transaction_status(status: &mut u32, live: u32) {
    const FABRIC_BITS: u32 =
        DPC_STATUS_END_VALID | DPC_STATUS_DMA_BUSY | DPC_STATUS_CMD_BUSY | DPC_STATUS_RUNNING;
    *status = (*status & !FABRIC_BITS) | (live & FABRIC_BITS);
}

/// Apply the three DPC STATUS mode clear/set command pairs (xbus, freeze,
/// flush) to a status word. Shared between the live STATUS write and the
/// pending-submission rollback mirror so an interleaved mode command survives
/// renderer cancellation.
fn apply_dpc_status_mode_commands(status: &mut u32, command: u32) {
    apply_device_clear_set_pair(status, command, 0, 1, DPC_STATUS_XBUS_DMEM_DMA);
    apply_device_clear_set_pair(status, command, 2, 3, DPC_STATUS_FREEZE);
    apply_device_clear_set_pair(status, command, 4, 5, DPC_STATUS_FLUSH);
}

/// Guest device time. Host wall-clock units cannot be converted implicitly.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Cycles(u64);

impl Cycles {
    pub const ZERO: Self = Self(0);

    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    pub const fn get(self) -> u64 {
        self.0
    }

    pub const fn checked_add(self, other: Self) -> Option<Self> {
        match self.0.checked_add(other.0) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }
}

/// Raw word-sized hardware-register address in the guest KSEG1 domain.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MmioAddr(u32);

impl MmioAddr {
    pub const fn new(value: u32) -> Self {
        Self(crate::mmio::canonical_register(value))
    }

    pub const fn get(self) -> u32 {
        self.0
    }

    pub const fn is_word_aligned(self) -> bool {
        self.0 & 3 == 0
    }
}

impl fmt::Display for MmioAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#010X}", self.0)
    }
}

/// N64 MI interrupt sources and their public `MI_INTR` bit positions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InterruptSource {
    Sp,
    Si,
    Ai,
    Vi,
    Pi,
    Dp,
}

impl InterruptSource {
    pub const fn bit(self) -> u32 {
        match self {
            Self::Sp => 1 << 0,
            Self::Si => 1 << 1,
            Self::Ai => 1 << 2,
            Self::Vi => 1 << 3,
            Self::Pi => 1 << 4,
            Self::Dp => 1 << 5,
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::Sp => 0,
            Self::Si => 1,
            Self::Ai => 2,
            Self::Vi => 3,
            Self::Pi => 4,
            Self::Dp => 5,
        }
    }
}

/// Move-only authorization for one HostKernel service of an enabled MI source.
///
/// Fields are private so callers cannot manufacture an acknowledgement from
/// a stale `MI_INTR` snapshot. [`DeviceFabric::commit_host_interrupt_service`]
/// consumes this value and revalidates the level and mask before clearing it.
#[derive(Debug)]
pub struct PreparedHostInterruptService {
    source: InterruptSource,
    occurrence: Option<InterruptOccurrence>,
}

/// Proof that one enabled MI source was acknowledged by HostKernel.
#[derive(Debug)]
pub struct ServicedHostInterrupt {
    source: InterruptSource,
}

impl ServicedHostInterrupt {
    pub const fn source(&self) -> InterruptSource {
        self.source
    }
}

/// One PI transfer request, shared by shim and raw-MMIO entry paths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PiDmaRequest {
    pub direction: DmaDirection,
    pub dram_addr: RdramAddr,
    pub device: PiDeviceAddress,
    pub len: u32,
}

/// One stereo 16-bit AI DMA buffer. `sample_rate_hz` is the true rate
/// returned by libultra after quantizing the programmed DAC rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AiDmaRequest {
    pub dram_addr: RdramAddr,
    pub len: u32,
    pub sample_rate_hz: u32,
}

/// Monotonic identity of one accepted AI FIFO buffer. Request fields are not
/// identity because a guest may legally reuse the same address and length.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AiDmaId(u64);

impl AiDmaId {
    pub const fn new(value: u64) -> Self {
        assert!(value != 0, "AI DMA identity must be nonzero");
        Self(value)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AiDmaStart {
    pub id: AiDmaId,
    pub request: AiDmaRequest,
    pub started_at: crate::EmulatedInstant,
    pub dacrate: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AiDmaAdmission {
    pub id: AiDmaId,
    pub request: AiDmaRequest,
    pub start: Option<AiDmaStart>,
}

/// Physical command source selected when a DPC END write is accepted.
/// XBUS reads the RSP's 4 KiB DMEM bank; ordinary submissions read the
/// 24-bit RDRAM physical domain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DpcSubmissionSource {
    Rdram,
    Dmem,
}

/// One renderer transaction owned by the device fabric until explicitly
/// committed or cancelled. The token prevents a stale renderer result from
/// advancing the CURRENT register of a later submission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DpcSubmission {
    pub token: u64,
    pub source: DpcSubmissionSource,
    pub start: u32,
    pub end: u32,
}

/// Exact device deadline reserved for one raw-DPC FullSync completion.
///
/// This receipt observes the deadline selected by the device fabric; it does
/// not choose a latency or grant host readiness any scheduling authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DpFullSyncSchedule {
    deadline: crate::EmulatedInstant,
}

impl DpFullSyncSchedule {
    pub const fn deadline(self) -> crate::EmulatedInstant {
        self.deadline
    }
}

/// Move-only reservation of an ordered RSP task's future DPC submissions.
/// Reserving allocates globally ordered fabric tokens but does not touch DPC
/// registers or make any renderer transaction pending. Members can only be
/// activated from the front through [`DeviceFabric::activate_reserved_dpc_submission`].
#[derive(Debug)]
pub struct ReservedDpcSubmissionBatch {
    submissions: Box<[DpcSubmission]>,
    next: usize,
}

impl ReservedDpcSubmissionBatch {
    /// All reserved identities in activation order. This read-only view lets
    /// a renderer bind its plans to the exact future fabric tokens.
    pub fn submissions(&self) -> &[DpcSubmission] {
        &self.submissions
    }

    /// Number of members not yet activated.
    pub fn remaining(&self) -> usize {
        self.submissions.len() - self.next
    }
}

/// A known-width RDP command parked until a later END exposes the remainder.
///
/// The DPC accepts END extensions in 8-byte increments, so a multiword command
/// straddles several END writes; hardware stalls CURRENT at that command's
/// start rather than decoding a truncated stream. This is the raw CPU MMIO
/// counterpart of the coalescing `fn64-abi`'s `coalesce_dp_submissions`
/// already performs for RSP-produced streams.
///
/// `retained_words` spans `command_start..exposed_end` and is **captured, not
/// a range to reread**: XBUS DMEM can change between END writes, so the bytes
/// admitted with the first END are the bytes that must be decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StalledDpc {
    pub source: DpcSubmissionSource,
    pub command_start: u32,
    pub exposed_end: u32,
    pub bytes_required: u32,
    pub retained_words: Vec<u32>,
}

/// Pointer-free architectural registers produced by one synchronous RSP run.
///
/// DPC command transactions are deliberately absent: renderer ownership is
/// committed separately through DeviceFabric::request_dpc_submission and
/// DeviceFabric::commit_dpc_submission. The public RSP Programmer's Guide,
/// chapter 4, defines the SP DMA/status/semaphore registers; the public
/// rcp.h register map defines the eight DPC registers carried here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RspExecutionState {
    pub pc: u32,
    pub sp_status: u32,
    pub sp_semaphore: bool,
    pub sp_dma_mem_addr: RspMemAddr,
    pub sp_dma_dram_addr: RdramAddr,
    pub sp_dma_readback: SpDmaReadback,
    pub dpc_start: u32,
    pub dpc_end: u32,
    pub dpc_current: u32,
    pub dpc_status: u32,
    pub dpc_clock: u32,
    pub dpc_busy: u32,
    pub dpc_pipe_busy: u32,
    pub dpc_tmem_busy: u32,
}

/// Host work made necessary by a successfully latched MMIO write.
///
/// The device mutation has already happened when this value is returned. A
/// production caller must perform the named host action before allowing the
/// guest to retire another instruction. In particular, a DPC request remains
/// pending until its exact token is committed or cancelled.
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use = "MMIO write effects must be handled before guest execution resumes"]
pub enum DeviceMmioWriteEffect {
    None,
    AiFrequencyChanged {
        sample_rate_hz: u32,
        /// Every accepted FIFO entry whose sample period changed. Slot zero
        /// is the current request (running or CONTROL-dormant); slot one is
        /// the queued successor.
        affected_dma_ids: [Option<AiDmaId>; 2],
    },
    AiDmaAccepted(AiDmaAdmission),
    AiDmaStarted(AiDmaStart),
    DpcSubmissionRequested {
        submission: DpcSubmission,
        /// Empty for a new stream; a continuation carries a clone of the
        /// fabric-owned stalled tail so the ABI can prepend it without
        /// rereading memory that may have changed.
        retained_tail: Vec<u32>,
    },
    /// A raw `SP_STATUS` write cleared HALT while the RSP was halted, which on
    /// hardware starts it executing IMEM from `SP_PC`. Reported as an effect so
    /// a host can run the RSP; the device models registers, not execution.
    ///
    /// Only the raw MMIO path produces this. `write_sp_status` is also called
    /// directly by the libultra `__osSpSetStatus` shim, which does not route
    /// through `write_mmio` because the HLE task lane kicks the RSP itself.
    RspStartRequested {
        pc: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SiDmaKind {
    DramToPif,
    PifToDram,
    ControllerQuery,
    ControllerRead,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SiDmaRequest {
    pub kind: SiDmaKind,
    pub dram_addr: RdramAddr,
}

impl SiDmaRequest {
    /// Only the populated prefix participates, even with host MMIO backing.
    pub fn installed_bytes(self, allocation_len: usize) -> usize {
        allocation_len
            .min(crate::rdram::DEFAULT_RDRAM_SIZE)
            .saturating_sub(self.dram_addr.offset() as usize)
            .min(64)
    }
}

/// One direct CPU-issued PIF control operation.
///
/// This is distinct from SI DMA: it owns the same serial engine and interrupt
/// source but has no RDRAM transfer or OS DMA-completion recipient.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PifControlCommand {
    TerminateBoot,
    WordWrite,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpDmaDirection {
    RdramToRsp,
    RspToRdram,
}

/// One fully latched SP DMA request. Length/count retain the hardware's
/// encoded-minus-one representation only at the register boundary; these
/// accessors expose the actual aligned transfer shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpDmaRequest {
    pub direction: SpDmaDirection,
    pub mem_addr: RspMemAddr,
    pub dram_addr: RdramAddr,
    pub encoded_len: u32,
}

impl SpDmaRequest {
    pub const fn line_len(self) -> usize {
        ((self.encoded_len & 0x0ff8) + 8) as usize
    }

    pub const fn line_count(self) -> usize {
        (((self.encoded_len >> 12) & 0xff) + 1) as usize
    }

    pub const fn skip(self) -> usize {
        ((self.encoded_len >> 20) & 0x0ff8) as usize
    }

    pub const fn total_bytes(self) -> usize {
        self.line_len() * self.line_count()
    }

    /// The registers of this transfer before it moves its first word.
    pub const fn readback_at_start(self) -> SpDmaReadback {
        SpDmaReadback {
            mem_addr: self.mem_addr.dma_aligned(),
            dram_addr: RdramAddr::from_offset(self.dram_addr.offset() & 0x00ff_fff8),
            length: self.encoded_len & 0xff8f_fff8,
        }
    }

    /// The registers this transfer leaves: each address is one past the last
    /// byte moved, COUNT is 0 and the row length has counted down to -8.
    pub const fn readback_at_end(self) -> SpDmaReadback {
        let last_row = (self.line_count() - 1) * (self.line_len() + self.skip());
        let dram = self.dram_addr.offset() as usize + last_row + self.line_len();
        let mem = self.mem_addr.offset() + self.total_bytes();
        SpDmaReadback {
            mem_addr: RspMemAddr::from_parts(self.mem_addr.bank(), (mem & 0x0ff8) as u16),
            dram_addr: RdramAddr::from_offset(dram as u32 & 0x00ff_fff8),
            length: self.encoded_len & 0xff80_0000 | 0x0ff8,
        }
    }
}

/// What the SP DMA registers read as: the running transfer, or the end of the
/// last one. A write is latched for the next transfer and cannot be read back
/// before that transfer begins, and `SP_RD_LEN` and `SP_WR_LEN` read the same
/// value (n64brew RSP Interface, "Double buffering" and "SP_DMA_RDLEN"; ISC
/// ares `n64/rsp/{io,dma}.cpp`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpDmaReadback {
    pub mem_addr: RspMemAddr,
    pub dram_addr: RdramAddr,
    pub length: u32,
}

impl SpDmaReadback {
    pub const RESET: Self = Self {
        mem_addr: RspMemAddr::from_parts(RspMemoryBank::Dmem, 0),
        dram_addr: RdramAddr::from_offset(0),
        length: 0,
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RcpTaskCompletion {
    Sp,
    Dp,
}

/// Architecturally observable completions produced by one RSP task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RcpTaskCompletionPlan {
    SpOnly,
    SpThenDpFullSync,
    BreakOnly,
    BreakThenDpFullSync,
    /// The microcode set its own HALT: no BROKE, no SP interrupt.
    SelfHaltOnly,
    SelfHaltThenDpFullSync,
}

impl RcpTaskCompletionPlan {
    const fn reaches_dp_full_sync(self) -> bool {
        matches!(self, Self::SpThenDpFullSync | Self::BreakThenDpFullSync | Self::SelfHaltThenDpFullSync)
    }

    const fn halts_itself(self) -> bool {
        matches!(self, Self::SelfHaltOnly | Self::SelfHaltThenDpFullSync)
    }

    /// The same completions for a task that ended by setting its own HALT.
    pub const fn by_self_halt(self) -> Self {
        if self.reaches_dp_full_sync() {
            Self::SelfHaltThenDpFullSync
        } else {
            Self::SelfHaltOnly
        }
    }
}

/// See [`DeviceFabric::sp_halt_wait`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpHaltWait {
    /// HALT is set and no task completion is outstanding.
    Halted,
    /// The in-flight task halts the RSP at this instant.
    CompletesAt(crate::EmulatedInstant),
    /// A chunked task is running; its completion is scheduled at a later
    /// host boundary once its final chunk commits.
    RunningUnscheduled,
    /// HALT is clear with no task in flight: nothing will ever set it.
    NoTaskInFlight { status: u32 },
}

/// How an SP task whose work is already done answers a CPU that sets SIG0, the
/// public yield request, before the task's completion is due.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SpYieldResponse {
    /// The completion keeps its deadline.
    #[default]
    RunsToCompletion,
    /// The task ends `delay_cycles` after the request, unless it ends sooner.
    /// It reports that it finished, never that it yielded.
    FinishEarly { delay_cycles: Cycles },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PiDomain {
    Domain1,
    Domain2,
}

impl PiDmaRequest {
    pub(crate) const fn completion(self) -> DmaCompletion {
        let Self { direction, dram_addr, device, len } = self;
        DmaCompletion { direction, dram_addr, device, len }
    }

    pub const fn domain(self) -> PiDomain {
        match self.device {
            PiDeviceAddress::RomOffset(_) | PiDeviceAddress::Dom1Addr3Offset(_) => {
                PiDomain::Domain1
            }
            PiDeviceAddress::SramOffset(_) => PiDomain::Domain2,
        }
    }

    /// Bound both the request and any extra bytes touched by aligned RDRAM
    /// reads or a device-to-RDRAM transfer that leaves a hole.
    pub fn rdram_end(&self) -> Option<u32> {
        let end = self.dram_addr.offset().checked_add(self.len)?;
        end.checked_add(8)?;
        match self.direction {
            DmaDirection::FromRdram => {
                let read = crate::pi_blocks::PiRead::new(self.dram_addr.offset(), self.len);
                Some(end.max(read.dram_end()))
            }
            DmaDirection::ToRdram => {
                let blocks = crate::pi_blocks::PiBlocks::new(self.dram_addr.offset(), self.len);
                Some(blocks.written_end().map_or(end, |written| written.max(end)))
            }
        }
    }
}

/// Decode the physical PI CART latch only when a raw length-register write
/// starts a transfer. The public libultra `osPiRawStartDma` manual defines
/// `OS_READ` as device-to-RDRAM and `OS_WRITE` as RDRAM-to-device; its PI
/// domain documentation keeps the physical bus window separate from the
/// device-relative address. The Unlicense libdragon PI behavior independently
/// programs WR_LEN for cartridge-to-RDRAM transfers and removes the Domain-1
/// Address-2 base before indexing ROM. Those constraints determine this
/// boundary; shim callers already supply a typed device-relative address.
fn decode_raw_pi_device_address(physical: u32) -> Result<PiDeviceAddress, DeviceFault> {
    if (PI_DOM1_ADDR2_START..PI_DOM1_ADDR2_END).contains(&physical) {
        Ok(PiDeviceAddress::RomOffset(physical - PI_DOM1_ADDR2_START))
    } else if (PI_DOM2_ADDR2_START..PI_DOM2_ADDR2_END).contains(&physical) {
        Ok(PiDeviceAddress::SramOffset(physical - PI_DOM2_ADDR2_START))
    } else if (crate::rom::PI_DOM1_ADDR3_BASE..=PI_DOM1_ADDR3_LAST).contains(&physical) {
        Ok(PiDeviceAddress::Dom1Addr3Offset(
            physical - crate::rom::PI_DOM1_ADDR3_BASE,
        ))
    } else {
        Err(DeviceFault::InvalidPiCartAddress { physical })
    }
}

fn physical_pi_device_range(device: PiDeviceAddress, len: u32) -> Result<u32, DeviceFault> {
    let (base, span, offset) = match device {
        PiDeviceAddress::RomOffset(offset) => (
            PI_DOM1_ADDR2_START,
            PI_DOM1_ADDR2_END - PI_DOM1_ADDR2_START,
            offset,
        ),
        PiDeviceAddress::SramOffset(offset) => (
            PI_DOM2_ADDR2_START,
            PI_DOM2_ADDR2_END - PI_DOM2_ADDR2_START,
            offset,
        ),
        PiDeviceAddress::Dom1Addr3Offset(offset) => (
            crate::rom::PI_DOM1_ADDR3_BASE,
            PI_DOM1_ADDR3_LAST - crate::rom::PI_DOM1_ADDR3_BASE + 1,
            offset,
        ),
    };
    let end = offset
        .checked_add(len)
        .ok_or(DeviceFault::InvalidPiDeviceRange { device, len })?;
    if offset >= span || end > span {
        return Err(DeviceFault::InvalidPiDeviceRange { device, len });
    }
    Ok(base + offset)
}

/// PI bus parameters exposed by the four domain timing registers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PiDomainTiming {
    pub latency: u8,
    pub pulse_width: u8,
    pub page_size: u8,
    pub release: u8,
}

/// Timing authority supplied to the device fabric.
///
/// The interface keeps completion authority independent from PI state/event
/// semantics and from either caller path. Production ROM installation selects
/// [`RcpPiTiming`]; synthetic hosts can retain an explicit fixed policy.
pub trait PiTimingModel {
    fn completion_latency(&self, request: PiDmaRequest, timing: PiDomainTiming) -> Cycles;

    /// Canonical policy bytes for deterministic fixed-cycle evidence.
    /// Implementors must bind every field that can change a future
    /// completion deadline; the release encoder adds its own length and
    /// domain separation.
    fn evidence_bytes(&self) -> Vec<u8>;
}

/// Explicit deterministic PI policy for hosts that do not yet install a
/// hardware-derived domain timing model. It never consults wall time and it
/// does not claim cycle-accuracy: every transfer completes after the supplied
/// fixed number of guest cycles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FixedPiTiming(pub Cycles);

impl PiTimingModel for FixedPiTiming {
    fn completion_latency(&self, _request: PiDmaRequest, _timing: PiDomainTiming) -> Cycles {
        self.0
    }

    fn evidence_bytes(&self) -> Vec<u8> {
        let mut bytes = b"fn64.pi-timing.fixed.v1\0".to_vec();
        bytes.extend_from_slice(&self.0.get().to_be_bytes());
        bytes
    }
}

/// PI completion timing derived from the programmed bus-domain registers and
/// transfer geometry.
///
/// The public Programming Manual, Chapter 27, defines latency, pulse width,
/// page size, and release duration as the PI bus speed controls but does not
/// publish a completion equation. The equation used here is independently
/// restated from ares' ISC-licensed N64 PI model at commit
/// `e4217366cf01f963441a9664197c36430400e70d`, `ares/n64/pi/dma.cpp`.
/// fn64 expresses deadlines in 93.75 MHz CPU cycles; ares' queue uses twice
/// that rate, so its three queue ticks per PI bus clock become a ceiling of
/// three CPU cycles per two PI bus clocks here.
///
/// This is reference-derived deterministic timing, not silicon-trace
/// certification. Keeping it behind [`PiTimingModel`] preserves the authority
/// boundary for a later measured replacement.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RcpPiTiming;

impl PiTimingModel for RcpPiTiming {
    fn completion_latency(&self, request: PiDmaRequest, timing: PiDomainTiming) -> Cycles {
        let len = u64::from(request.len)
            .checked_add(1)
            .expect("PI timing transfer length overflow")
            & !1;
        let page_shift = u32::from(timing.page_size) + 2;
        let page_size = 1u64 << page_shift;
        let page_mask = page_size - 1;
        // Every supported PI window base is aligned to every representable
        // page size, so the typed device-relative offset has the same page phase as
        // the physical bus address.
        let first = u64::from(request.device.offset());
        let last = first
            .checked_add(len - 2)
            .expect("PI timing transfer range overflow");
        let first_page = first >> page_shift;
        let last_page = last >> page_shift;
        let pages = last_page - first_page + 1;

        let (buffers, partial_bytes) = if first_page == last_page {
            if len == 128 {
                (1, 0)
            } else {
                (0, len)
            }
        } else {
            let full_first = first & page_mask == 0;
            let full_last = (last + 2) & page_mask == 0;
            let mut buffers = u64::from(full_first) + u64::from(full_last);
            let mut partial_bytes = 0;
            if !full_first {
                partial_bytes += page_size - (first & page_mask);
            }
            if !full_last {
                partial_bytes += (last & page_mask) + 2;
            }
            if first_page + 1 < last_page {
                buffers += (pages - 2) * page_size / 128;
            }
            (buffers, partial_bytes)
        };

        let page_clocks = (14 + u64::from(timing.latency) + 1) * pages;
        let halfword_clocks =
            (u64::from(timing.pulse_width) + 1 + u64::from(timing.release) + 1) * len / 2;
        let pi_bus_clocks = page_clocks
            .checked_add(halfword_clocks)
            .and_then(|cycles| cycles.checked_add(buffers * 28))
            .and_then(|cycles| cycles.checked_add(partial_bytes))
            .expect("PI timing cycle count overflow");
        let cpu_cycles = pi_bus_clocks
            .checked_mul(3)
            .expect("PI timing clock conversion overflow")
            .div_ceil(2);
        Cycles::new(cpu_cycles)
    }

    fn evidence_bytes(&self) -> Vec<u8> {
        b"fn64.pi-timing.rcp-domain.v1\0".to_vec()
    }
}

impl RcpPiTiming {
    /// CPU cycles one direct 32-bit CPU read from a PI domain takes: the same
    /// bus equation as a 4-byte transfer within one page. With retail header
    /// timing this is 194 cycles, inside n64-systemtest's "Reading from cart
    /// takes about 130-200 cycles" (`src/tests/cart_memory/write.rs`).
    pub fn direct_word_read_cycles(timing: PiDomainTiming) -> u64 {
        let request = PiDmaRequest {
            direction: DmaDirection::ToRdram,
            dram_addr: RdramAddr::from_offset(0),
            device: PiDeviceAddress::RomOffset(0),
            len: 4,
        };
        Self.completion_latency(request, timing).get()
    }
}

/// OS-facing work produced after a device event is fully committed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceNotification {
    PiDmaComplete(DmaCompletion),
    AiDmaComplete(AiDmaRequest),
    AiDmaStarted(AiDmaStart),
    SiDmaComplete(SiDmaRequest),
    PifControlComplete {
        command: PifControlCommand,
        interrupt: InterruptOccurrence,
    },
    ViRetrace {
        at: crate::EmulatedInstant,
    },
    RcpTaskComplete(RcpTaskCompletion),
}

/// Exact identity of one physical interrupt assertion.
///
/// `event_sequence` is the device-heap identity reserved when the operation
/// was admitted. Pairing it with the assertion instant prevents a later level
/// from satisfying a stale HostKernel service route for the same MI source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InterruptOccurrence {
    pub source: InterruptSource,
    pub at: crate::EmulatedInstant,
    pub event_sequence: u64,
}

/// Observable device transition, ordered at one guest cycle by `sequence`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceTraceEvent {
    pub at: crate::EmulatedInstant,
    pub sequence: u64,
    pub kind: DeviceTraceKind,
}

/// Constant-space counts of accepted device transitions. These remain active
/// when diagnostic event retention is disabled, so long exploratory runs can
/// report progress without growing an unbounded trace vector.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeviceTraceSummary {
    pub events: u64,
    pub pi_dma_started: u64,
    pub si_dma_started: u64,
    pub ai_dma_started: u64,
    pub sp_dma_started: u64,
    pub sp_tasks_admitted: u64,
    pub rcp_tasks_started: u64,
    pub rcp_tasks_completed: u64,
    pub vi_interrupts: u64,
}

impl DeviceTraceSummary {
    fn record(&mut self, kind: DeviceTraceKind) {
        self.events = self
            .events
            .checked_add(1)
            .expect("device event count overflow");
        let counter = match kind {
            DeviceTraceKind::PiDmaStarted(_) => Some(&mut self.pi_dma_started),
            DeviceTraceKind::SiDmaStarted(_) => Some(&mut self.si_dma_started),
            DeviceTraceKind::AiDmaStarted(_) => Some(&mut self.ai_dma_started),
            DeviceTraceKind::SpDmaStarted(_) => Some(&mut self.sp_dma_started),
            DeviceTraceKind::SpTaskAdmitted { .. } => Some(&mut self.sp_tasks_admitted),
            DeviceTraceKind::RcpTaskStarted { .. } => Some(&mut self.rcp_tasks_started),
            DeviceTraceKind::RcpTaskComplete(_) => Some(&mut self.rcp_tasks_completed),
            DeviceTraceKind::ViInterrupt => Some(&mut self.vi_interrupts),
            _ => None,
        };
        if let Some(counter) = counter {
            *counter = counter.checked_add(1).expect("device event count overflow");
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceTraceKind {
    PiDmaStarted(PiDmaRequest),
    /// Every byte of the transfer is in memory. Recorded once a transfer: with
    /// the last block of one that lands block by block, never for a reset one.
    PiBytesCommitted(PiDmaRequest),
    PiBusyCleared,
    AiDmaStarted(AiDmaRequest),
    AiDmaComplete(AiDmaRequest),
    SiDmaStarted(SiDmaRequest),
    SiBytesCommitted(SiDmaRequest),
    PifControlStarted(PifControlCommand),
    PifControlComplete(PifControlCommand),
    SiBusyCleared,
    SpDmaStarted(SpDmaRequest),
    SpDmaQueued(SpDmaRequest),
    SpDmaBytesCommitted(SpDmaRequest),
    SpDmaBusyCleared,
    SpTaskAdmitted {
        task_addr: RdramAddr,
        header: crate::rsp::OsTaskHeader,
    },
    ViInterrupt,
    RcpTaskStarted {
        needs_dp: bool,
    },
    RcpTaskComplete(RcpTaskCompletion),
    MiInterruptRaised(InterruptSource),
    MiInterruptCleared(InterruptSource),
    NotificationReady(DeviceNotification),
}

/// Typed failure at the raw/shim device boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DeviceFault {
    /// An END write arrived while a tail was parked, but it does not continue
    /// that stream. A mismatched source, a latched START, or a non-advancing
    /// END are all real stream boundaries -- concatenating across one would
    /// splice unrelated commands, which is exactly what an XBUS ring wrap
    /// looks like.
    #[error(
        "invalid stalled DPC continuation: expected {expected_source:?} bytes after \
         {exposed_end:#010X}, got {received_source:?} END {received_end:#010X}, \
         START_VALID={start_valid}"
    )]
    InvalidStalledDpcContinuation {
        expected_source: DpcSubmissionSource,
        received_source: DpcSubmissionSource,
        exposed_end: u32,
        received_end: u32,
        start_valid: bool,
    },
    #[error("unaligned MMIO word access at {addr}")]
    UnalignedMmio {
        addr: MmioAddr,
    },
    #[error("unmodeled MMIO read at {addr}")]
    UnmodeledMmioRead {
        addr: MmioAddr,
    },
    #[error("unmodeled MMIO write at {addr}: {value:#010X}")]
    UnmodeledMmioWrite {
        addr: MmioAddr,
        value: u32,
    },
    #[error("PI DMA start while the PI channel is busy")]
    PiBusy,
    #[error("AI DMA start while both FIFO slots are occupied")]
    AiFull,
    #[error(
        "AI_DACRATE transition {current:#x}->{requested:#x} while the AI FIFO is active has no admitted hardware behavior"
    )]
    AiDacrateWhileBusy {
        current: u32,
        requested: u32,
    },
    #[error(
        "AI_BITRATE transition {current:#x}->{requested:#x} while the AI FIFO is active has no admitted hardware behavior"
    )]
    AiBitrateWhileBusy {
        current: u32,
        requested: u32,
    },
    #[error(
        "AI DMA sample-rate metadata {request} Hz does not match the public DAC rate {register} Hz"
    )]
    AiSampleRateMismatch {
        request: u32,
        register: u32,
    },
    #[error(
        "AI DMA DRAM address must fit the aligned public 24-bit field, got {address:#010X}"
    )]
    InvalidAiDramAddress {
        address: u32,
    },
    #[error(
        "AI DMA length must fit the public 18-bit field with its low three bits clear, got {len:#010X}"
    )]
    InvalidAiDmaLength {
        len: u32,
    },
    #[error("AI DMA range [{address:#010X}, +{len:#010X}) exceeds the 24-bit physical domain")]
    AiDmaRangeOverflow {
        address: u32,
        len: u32,
    },
    #[error("AI DMA length must be nonzero")]
    ZeroLengthAiDma,
    #[error("AI DMA sample rate must be nonzero")]
    ZeroAiSampleRate,
    #[error("AI DAC rate requires an IPL-selected television clock before guest execution")]
    AiClockUnconfigured,
    #[error("VI field interval must be nonzero")]
    ZeroViInterval,
    #[error("SI operation started while the SI channel is busy")]
    SiBusy,
    #[error("unsupported PIF control byte {control:#04x}")]
    UnsupportedPifControl {
        control: u8,
    },
    #[error("RSP task start while SP is busy")]
    SpBusy,
    #[error("RSP task completion without an in-flight task")]
    SpNotRunning,
    #[error("invalid SP signal write at index {index}")]
    InvalidSpSignalWrite { index: usize },
    #[error("SP DMA start while active and pending slots are full")]
    SpDmaFull,
    #[error("SP DMA rejected: {0}")]
    SpDmaMemory(RspMemoryError),
    #[error("SP DMA DRAM addressing overflows the 24-bit physical domain: {request:?}")]
    SpDmaDramRangeOverflow {
        request: SpDmaRequest,
    },
    #[error(
        "synchronous RSP execution PC must be an aligned canonical low-12 address, got {pc:#010X}"
    )]
    InvalidRspExecutionPc {
        pc: u32,
    },
    #[error("SP task load while the RSP is not halted")]
    SpTaskNotHalted,
    #[error(
        "SP task {field} RDRAM span [{offset:#010X}, +{len:#X}) exceeds installed RDRAM ({installed_len:#X} bytes)"
    )]
    SpTaskRdramOutOfBounds {
        field: &'static str,
        offset: u32,
        len: usize,
        installed_len: usize,
    },
    #[error("SP task boot microcode size {size:#x} does not fit the 4 KiB IMEM bank")]
    InvalidSpTaskBootSize {
        size: u32,
    },
    #[error("graphics task start while DP is busy")]
    DpBusy,
    #[error("invalid {submission_source:?} DPC command range [{start:#010X}, {end:#010X})")]
    InvalidDpcRange {
        submission_source: DpcSubmissionSource,
        start: u32,
        end: u32,
    },
    #[error("DPC transaction completion without a pending submission")]
    NoPendingDpcSubmission,
    /// A second DPC batch handoff, or a submission cancel, while a handed-off
    /// batch's retirement is still unredeemed; or a handoff whose deadline
    /// would precede an already scheduled retirement.
    #[error("a handed-off DPC batch retirement is still outstanding")]
    DpcRetirementOutstanding,
    /// Device time reached a handed-off batch's retirement deadline before
    /// the host joined the renderer and redeemed its ticket.
    #[error("DPC batch retirement at {deadline:?} was reached before its renderer join")]
    DpcRetirementUnjoined { deadline: crate::EmulatedInstant },
    /// A ticket names no scheduled retirement.
    #[error("DPC retirement token {token} is not scheduled")]
    UnknownDpcRetirement { token: u64 },
    /// Redemption while a batch member transaction is still uncommitted.
    #[error("DPC retirement redeemed while a batch member transaction is still pending")]
    DpcRetirementMembersUncommitted,
    #[error(
        "DPC transaction token {received_token} does not own pending token {pending_token}"
    )]
    StaleDpcSubmission {
        pending_token: u64,
        received_token: u64,
    },
    #[error("PI DMA length must be nonzero")]
    ZeroLengthPiDma,
    #[error("PI encoded DMA length {encoded:#010X} overflows")]
    PiLengthOverflow {
        encoded: u32,
    },
    #[error(
        "PI device-relative range {device:?} + {len:#x} bytes escapes its physical domain"
    )]
    InvalidPiDeviceRange {
        device: PiDeviceAddress,
        len: u32,
    },
    #[error(
        "PI CART address {physical:#010X} is outside supported Domain-1/2 Address-2 windows"
    )]
    InvalidPiCartAddress {
        physical: u32,
    },
    #[error("PI transfer rejected: {0}")]
    PiTransfer(PiDmaError),
    #[error("device-event deadline overflow")]
    DeadlineOverflow,
    #[error(
        "device time cannot move backward from {} to {} cycles",
        now.get(),
        requested.get()
    )]
    TimeWentBack {
        now: crate::EmulatedInstant,
        requested: crate::EmulatedInstant,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PendingPi {
    token: u64,
    request: PiDmaRequest,
    bytes: PiBytes,
}

/// When the bytes of the PI transfer in hand reach memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PiBytes {
    /// All of them, when it completes.
    AtCompletion,
    /// All of them, before the PI started it: the libultra shims copy when the
    /// guest asks. Completion must not copy again, because a guest write since
    /// then wins.
    Moved,
    /// Block by block.
    Blocks(PiBlockProgress),
}

/// How far a device-to-RDRAM transfer has got. Its one scheduled event stands
/// at the time the next block lands, and at `completes_at` for the last.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PiBlockProgress {
    pub started_at: crate::EmulatedInstant,
    pub completes_at: crate::EmulatedInstant,
    /// The bus timing when it started. The guest can program the next one.
    pub timing: PiDomainTiming,
    /// Bytes fetched for the blocks that are in RDRAM.
    pub landed: u32,
}

/// Blocks that land together: up to `end` fetched bytes.
pub(crate) struct PiBlockLanding {
    lands_at: crate::EmulatedInstant,
    end: u32,
    last: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PendingAi {
    paused_remaining: Option<u32>,
    id: AiDmaId,
    token: u64,
    request: AiDmaRequest,
    started_at: crate::EmulatedInstant,
    deadline: crate::EmulatedInstant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct QueuedAi {
    id: AiDmaId,
    request: AiDmaRequest,
}

/// Public DPC performance counters expose a 24-bit modulo domain. See
/// [`DpcRegisters::accrue`] for how device time advances them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DpcCounter24(u32);

impl DpcCounter24 {
    const ZERO: Self = Self(0);

    const fn from_register(value: u32) -> Self {
        Self(value & DPC_COUNTER_MASK)
    }

    const fn get(self) -> u32 {
        self.0
    }

    const fn advanced(self, rdp_clocks: u64) -> Self {
        let wrapped = (rdp_clocks & DPC_COUNTER_MASK as u64) as u32;
        Self(self.0.wrapping_add(wrapped) & DPC_COUNTER_MASK)
    }
}

/// RDP clocks elapsed on the absolute device timeline through `instant`.
///
/// Nintendo's published clock table gives 93.75 MHz for the CPU master clock
/// and 62.5 MHz for the RCP, so one RDP clock is 3/2 master cycles. Counting
/// from the absolute origin keeps the fractional phase: the clocks between two
/// instants are the difference of their projections, which is additive across
/// any split of the interval.
pub(crate) const fn rdp_clocks_through(instant: crate::EmulatedInstant) -> u64 {
    instant.get() / 3 * 2 + instant.get() % 3 * 2 / 3
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DpcRegisters {
    start: u32,
    end: u32,
    current: u32,
    status: u32,
    clock: DpcCounter24,
    busy: DpcCounter24,
    pipe_busy: DpcCounter24,
    tmem_busy: DpcCounter24,
}

impl DpcRegisters {
    // Completing a fetch frees the command buffer. The pipeline and its
    // clock stay live until FullSync (HARDWARE-AMBIGUITY.md, 55).
    fn commit_range(&mut self, end: u32) {
        self.current = end;
        self.status |= DPC_STATUS_RUNNING;
        self.status &= !(DPC_STATUS_END_VALID | DPC_STATUS_DMA_BUSY | DPC_STATUS_CMD_BUSY);
    }

    /// Advance the performance counters across `[from, to)`, during which the
    /// DP busy state was constant.
    ///
    /// The *RSP Programmer's Guide* register descriptions (`$c12`-`$c15`,
    /// pp. 91-93; see the DPC counter paragraph in `docs/DESIGN.md`) define CLOCK as
    /// advancing every RDP clock and BUFBUSY, PIPEBUSY, and TMEM as advancing
    /// only while the command buffer, pipeline, or TMEM load is busy. fn64 has
    /// no RDP-internal timing, so all three busy counters advance across the
    /// whole modeled DP busy interval. Between two samples with no clear or
    /// wrap in between, each busy delta is therefore at most the CLOCK delta.
    /// That interval's length is fn64's scheduling policy, not measured RDP
    /// time, so the busy values are not a hardware bound.
    fn accrue(
        &mut self,
        from: crate::EmulatedInstant,
        to: crate::EmulatedInstant,
        dp_busy: bool,
    ) {
        let elapsed = rdp_clocks_through(to) - rdp_clocks_through(from);
        self.clock = self.clock.advanced(elapsed);
        if dp_busy {
            self.busy = self.busy.advanced(elapsed);
            self.pipe_busy = self.pipe_busy.advanced(elapsed);
            self.tmem_busy = self.tmem_busy.advanced(elapsed);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PendingDpc {
    submission: DpcSubmission,
    rollback: DpcRegisters,
    dma_completed_early: bool,
    tail_flushed: bool,
}

/// Command bit 0x01 of PIF RAM byte 63: parse the written Joybus frame.
pub(crate) const PIF_COMMAND_CONFIGURE_JOYBUS: u8 = 0x01;
/// Command bit 0x02 of PIF RAM byte 63: answer the CIC-NUS-6105 challenge.
pub(crate) const PIF_COMMAND_CIC_CHALLENGE: u8 = 0x02;

/// A pending SI transaction that will run PIF commands at `deadline`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingPifExecution {
    pub deadline: crate::EmulatedInstant,
    /// The PIF RAM the read will execute: a raw PIF-to-DRAM read or a staged
    /// Controller Manager command.
    pub image: [u8; 64],
    /// No other event is ordered before this one, so admitting it now commits
    /// nothing out of order. PIF RAM cannot change while SI is busy, so
    /// `image` is final either way.
    pub first_in_event_order: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PendingSi {
    Dma {
        token: u64,
        request: SiDmaRequest,
        staged_write: Option<[u8; 64]>,
    },
    PifControl {
        token: u64,
        command: PifControlCommand,
    },
}

impl PendingSi {
    pub(crate) const fn token(self) -> u64 {
        match self {
            Self::Dma { token, .. } | Self::PifControl { token, .. } => token,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PendingSpDma {
    token: u64,
    request: SpDmaRequest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeviceEvent {
    Pi { token: u64 },
    Ai { token: u64 },
    Si { token: u64 },
    PifControl { token: u64 },
    SpDma { token: u64 },
    Vi { token: u64 },
    Sp { token: u64, raw_break: bool },
    SpSignal { token: u64, command: u32 },
    Dp { token: u64 },
    DpcPublish { token: u64, run: u32 },
    DpcRetire { token: u64 },
}

impl DeviceEvent {
    /// Whether this event is the RSP task `task` acting: its completion, or a
    /// status command it issued.
    pub(crate) const fn belongs_to_sp_task(&self, task: u64) -> bool {
        matches!(*self, Self::Sp { token, .. } | Self::SpSignal { token, .. } if token == task)
    }

    /// Whether this event halts the RSP task `task`: by BREAK, or by the
    /// SET_HALT the microcode wrote itself.
    pub(crate) const fn stops_sp_task(&self, task: u64) -> bool {
        match *self {
            Self::Sp { token, .. } => token == task,
            Self::SpSignal { token, command } => {
                token == task && sp_status_command_sets_halt(command)
            }
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScheduledDeviceEventKind {
    Pi,
    Ai,
    Si,
    PifControl,
    SpDma,
    Vi,
    Sp,
    RawBreak,
    SpSignal(u32),
    Dp,
    DpcPublish,
    DpcRetire,
}

/// One scheduled early target-run publication owned by an outstanding DPC
/// batch retirement. Redeemed when the host writes that run's bytes into RDRAM
/// at its deterministic prefix deadline; firing unredeemed is a loud fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingDpcPublication {
    pub(crate) retirement_token: u64,
    pub(crate) event_token: u64,
    pub(crate) run: u32,
    pub(crate) deadline: crate::EmulatedInstant,
    pub(crate) redeemed: bool,
}

impl PendingDpcPublication {
    pub const fn retirement_token(self) -> u64 {
        self.retirement_token
    }

    pub const fn event_token(self) -> u64 {
        self.event_token
    }

    pub const fn run(self) -> u32 {
        self.run
    }

    pub const fn deadline(self) -> crate::EmulatedInstant {
        self.deadline
    }

    pub const fn redeemed(self) -> bool {
        self.redeemed
    }
}

/// What retiring a handed-off DPC batch makes guest-visible at its deadline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DpcRetirementCompletion {
    /// The batch reached SYNC_FULL: the deadline raises MI-DP and the batch
    /// holds the sole DP completion slot (`pending_dp`) until then.
    FullSync,
    /// No SYNC_FULL: the deadline only ends the batch's emulated execution.
    NoInterrupt,
}

/// One scheduled DPC batch retirement in the device fabric.
///
/// `redeemed` records that the host joined the renderer and committed every
/// member before the deadline; an unredeemed retirement whose deadline is due
/// is a loud fault, never a silent late completion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingDpcRetirement {
    pub(crate) token: u64,
    pub(crate) deadline: crate::EmulatedInstant,
    pub(crate) completion: DpcRetirementCompletion,
    pub(crate) redeemed: bool,
}

impl PendingDpcRetirement {
    pub const fn token(self) -> u64 {
        self.token
    }

    pub const fn deadline(self) -> crate::EmulatedInstant {
        self.deadline
    }

    pub const fn completion(self) -> DpcRetirementCompletion {
        self.completion
    }

    pub const fn redeemed(self) -> bool {
        self.redeemed
    }
}

/// Sole host-side authority over one outstanding DPC batch retirement.
///
/// Move-only: no `Clone`, no public constructor. It is minted only by
/// [`DeviceFabric::hand_off_dpc_batch`] and consumed only by
/// [`DeviceFabric::redeem_dpc_retirement`] or
/// [`DeviceFabric::cancel_dpc_retirement`]. Dropping it leaves the fabric
/// retirement unredeemed, so advancing time to its deadline faults with
/// [`DeviceFault::DpcRetirementUnjoined`].
#[must_use = "an outstanding DPC retirement must be redeemed or cancelled before its deadline"]
#[derive(Debug, PartialEq, Eq)]
pub struct DpcRetirementTicket {
    pub(crate) token: u64,
    pub(crate) deadline: crate::EmulatedInstant,
    pub(crate) completion: DpcRetirementCompletion,
}

impl DpcRetirementTicket {
    pub const fn token(&self) -> u64 {
        self.token
    }

    pub const fn deadline(&self) -> crate::EmulatedInstant {
        self.deadline
    }

    pub const fn completion(&self) -> DpcRetirementCompletion {
        self.completion
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScheduledDeviceEventSnapshot {
    pub at: crate::EmulatedInstant,
    pub sequence: u64,
    pub token: u64,
    pub kind: ScheduledDeviceEventKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingPiSnapshot {
    pub token: u64,
    pub request: PiDmaRequest,
    /// `None` when the transfer does not land block by block.
    pub blocks: Option<PiBlockProgress>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingAiSnapshot {
    pub paused_remaining: Option<u32>,
    pub id: AiDmaId,
    pub token: u64,
    pub request: AiDmaRequest,
    pub started_at: crate::EmulatedInstant,
    pub deadline: crate::EmulatedInstant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueuedAiSnapshot {
    pub id: AiDmaId,
    pub request: AiDmaRequest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingDpcSnapshot {
    pub submission: DpcSubmission,
    pub rollback_start: u32,
    pub rollback_end: u32,
    pub rollback_current: u32,
    pub rollback_status: u32,
    pub tail_flushed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingSiSnapshot {
    Dma {
        token: u64,
        request: SiDmaRequest,
        staged_write: Option<[u8; 64]>,
    },
    PifControl {
        token: u64,
        command: PifControlCommand,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingSpDmaSnapshot {
    pub token: u64,
    pub request: SpDmaRequest,
}

/// Guest-visible PI/MI snapshot used by deterministic traces and tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceSnapshot {
    pub now: crate::EmulatedInstant,
    pub pi_dram_addr: RdramAddr,
    pub pi_cart_addr: u32,
    /// Busy bits only. A guest `PI_STATUS` read also carries
    /// [`PI_STATUS_INTERRUPT`], which this projection leaves to `mi_pending`.
    pub pi_status: u32,
    pub ai_status: u32,
    pub ai_length: u32,
    pub ai_dram_addr: RdramAddr,
    pub ai_control: u32,
    pub ai_dacrate: u32,
    pub ai_bitrate: u32,
    pub si_dram_addr: RdramAddr,
    pub si_status: u32,
    pub vi_current: u32,
    pub vi_intr: u32,
    pub vi_v_sync: u32,
    pub tv_type: Option<TvType>,
    pub vi_field_interval: Option<Cycles>,
    pub sp_busy: bool,
    pub sp_status: u32,
    pub sp_mem_addr: RspMemAddr,
    pub sp_dram_addr: RdramAddr,
    pub sp_imem_generation: u64,
    pub dp_busy: bool,
    pub dpc_start: u32,
    pub dpc_end: u32,
    pub dpc_current: u32,
    pub dpc_status: u32,
    pub dpc_clock: u32,
    pub dpc_busy: u32,
    pub dpc_pipe_busy: u32,
    pub dpc_tmem_busy: u32,
    pub pending_dpc: Option<DpcSubmission>,
    pub mi_pending: u32,
    pub mi_mask: u32,
    pub pi_domain1: PiDomainTiming,
    pub pi_domain2: PiDomainTiming,
}

/// First direct cartridge store still visible on the PI bus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PiCartWrite {
    pub word: u32,
    pub expires_at: crate::EmulatedInstant,
}

/// Release-only, future-state-complete view of the modeled device fabric.
///
/// [`DeviceSnapshot`] intentionally remains the compact guest-register view
/// used by ordinary runtime code. This evidence view additionally binds all
/// modeled memory, queues, policy, and scheduled ordering that can make the
/// same later input produce a different device result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceEvidenceSnapshot {
    pub guest: DeviceSnapshot,
    pub pi_timing_policy: Vec<u8>,
    pub pi_buffer: crate::pi_blocks::PiBuffer,
    pub cart_write: Option<PiCartWrite>,
    pub pi_bus_latch: u32,
    pub diagnostics: DiagnosticRegisters,
    pub si_word_addr: u16,
    pub si_word_data: u32,
    pub pending_pi: Option<PendingPiSnapshot>,
    pub current_ai: Option<PendingAiSnapshot>,
    pub queued_ai: Option<QueuedAiSnapshot>,
    pub ai_dma_address_carry: bool,
    pub pending_dpc: Option<PendingDpcSnapshot>,
    pub pending_si: Option<PendingSiSnapshot>,
    pub si_dma_error: bool,
    /// Fixed SI DMA latency override installed via `DeviceFabric::set_si_latency`,
    /// or `Cycles::ZERO` when the default hardware Joybus timing model is active.
    pub si_latency: Cycles,
    pub pif_control_latency: Cycles,
    pub mi_interrupt_occurrences: [Option<InterruptOccurrence>; 6],
    pub pif_ram: [u8; 64],
    pub joybus_frame_configured: bool,
    pub rsp_dmem: [u8; RSP_MEMORY_BANK_SIZE],
    pub rsp_imem: [u8; RSP_MEMORY_BANK_SIZE],
    pub sp_dma_readback: SpDmaReadback,
    pub sp_pc: u32,
    pub sp_semaphore: bool,
    pub active_sp_dma: Option<PendingSpDmaSnapshot>,
    pub queued_sp_dma: Option<SpDmaRequest>,
    pub sp_dma_setup_cycles: Cycles,
    pub vi_registers: [u32; 14],
    pub vi_epoch: crate::EmulatedInstant,
    pub pending_vi_token: Option<u64>,
    pub pending_sp_token: Option<u64>,
    pub sp_yield_response: SpYieldResponse,
    pub sp_full_sync_token: Option<u64>,
    pub pending_dp_token: Option<u64>,
    pub scheduled_events: Vec<ScheduledDeviceEventSnapshot>,
    pub next_event_sequence: u64,
    pub next_ai_dma_id: u64,
    pub save_bytes: Option<Vec<u8>>,
    pub pending_eeprom_write: Option<crate::rom::PendingEepromWriteSnapshot>,
}

/// One authoritative device state machine.
pub mod access_cost;
mod diagnostics;
pub use diagnostics::DiagnosticRegisters;
mod fabric;
mod fabric_ops;
mod pi_raw_trace;
mod pif_dma;
mod save_state;
pub use save_state::{
    CartridgeSaveState, DeviceFabricState, FabricQEvAudit, FabricQuietSnapshot, SaveBlocker,
};
mod si_timing;
pub use fabric::*;
pub use fabric_ops::ReadyDpcFabricCommit;
pub use pif_dma::PifDmaLatch;

#[cfg(test)]
#[allow(unused_must_use)]
mod tests;
