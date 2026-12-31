//! Recompile-time deterministic two-run boot capture (`#765`).
//!
//! Executes a normalized ROM's early boot corridor twice on isolated host
//! threads from fresh 8 MiB `Rdram` and `RecompContext` state under a bounded
//! instruction budget, observes newly written and executed RDRAM code spans
//! (including direct KSEG0/KSEG1, Expansion Pak RDRAM, and `tlbwi`/`tlbwr`
//! mapped `KUSEG`/`KSEG2` segments), enforces bit-exact SHA-256 agreement
//! across both runs, and admits verified captured banks into [`FactDb`] as
//! content-free [`EvaluatedImageReceiptV1`] records for static Rust codegen.

use crate::banks::{
    discover_boot_bank, validate_resident_boot_overwrites,
    validate_resident_boot_prefix_trim_with_overwrites, BootBankDiscovery, BootRomSpan,
    BootTailTrimRefusal, OverlaySlice, BOOT_BANK, BOOT_COPY_ROM_START, BOOT_COPY_SIZE,
};
use crate::cfg::{classify_control, BlockTerminator, Cfg, ControlOp};
use crate::facts::{
    function_entry_subject, BankAddr, BankId, CandidateDetector, EvaluatedImageReceiptV1, Fact,
    FactDb, FunctionEntryEvidence, MaterializationEvaluatorV1, MaterializedImageSourceV1,
    ProofState, RomAddressSpace,
};
use crate::materialized_image::{
    evaluate_materialized_image_with_cache_v1, MaterializedBackingSpanCacheV1,
    MaterializedImageLimitsV1,
};
use crate::resolve::build_cfg_value_set_closed;
use crate::snapshot::derive_boot_authority_roots;
use crate::NormalizedRom;
use rsp_task_model::{RspModelFault, SpDmaDirection, SpRegisterFile, SpScratchpad};
use fn64_cpu_runtime::decoder::decode;
use fn64_cpu_runtime::{
    notify_pi_dma_write, notify_sp_dma_write, set_mmio_hooks, set_write_observer, AlignedDirectWordAddress,
    BankId as RuntimeBankId, BlockExit, CartridgeReadOutcome, CartridgeStoreOutcome,
    CartridgeWordPort, DynamicMappedErrorV1, DynamicMappedUnitCatalogV1, ExecutionKey, GuestPc,
    GuestWriteEvent, InstructionBudget, MmioOutcome, MmioPort, Rdram, RecompContext, TlbEntryRaw,
    TranslatedInstructionAddress, RDRAM_LEN,
};
use fn64_runtime::pi_blocks::{PiAddresses, PiBlocks, PiBuffer, PiRead};
use fn64_runtime::rom::{fill_open_bus_dma, PI_DOM1_ADDR3_BASE};
use fn64_abi::{BootCaptureDom2, BootDeviceProfile};
use fn64_runtime::{
    Cycles, DmaDirection, Ipl3Build, IplBootGlobals, PiDomainTiming, RcpPiTiming, TvType,
    AI_DRAM_ADDR_MASK, AI_LEN_MASK, AI_STATUS_BUSY, AI_STATUS_ENABLED, AI_STATUS_FULL,
    PI_STATUS_IO_BUSY,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

mod contrast;
mod generations;
mod reconcile;
mod rsp_task_model;
mod vector_save;

pub use vector_save::vector_save_slots;
use vector_save::VectorSave;

use generations::{
    captured_bank_name, check_generation_caps, Boundary, Fence, GenerationLedger, ObservedRoots,
};
pub use generations::{GenerationCap, MAX_GENERATIONS_PER_PAGE, MAX_TOTAL_GENERATIONS};
pub use reconcile::{AdmittedBootCaptureBankV1, BootCaptureAdmissionV1};

pub const BOOT_CAPTURE_RECEIPT_SCHEMA_V1: &str = "fn64.boot-capture-receipt.v1";
pub const BOOT_CAPTURE_RECEIPT_SCHEMA_V2: &str = "fn64.boot-capture-receipt.v2";
pub const DEFAULT_BOOT_CAPTURE_INSTRUCTION_BUDGET: u32 = 250_000;
pub const MAX_BOOT_CAPTURE_RDRAM_BYTES: u32 = RDRAM_LEN as u32;
// The seeded osMemSize is the runtime's RDRAM size; capture must model the same device.
const _: () = assert!(RDRAM_LEN == fn64_runtime::rdram::DEFAULT_RDRAM_SIZE);

/// Standard N64 Joybus controller button bitmasks (big-endian `u16` wire layout;
/// N64 Programming Manual Chapter 26 `OSContPad` `A_BUTTON`/`B_BUTTON`/`START_BUTTON`,
/// n64brew wiki Joybus standard-controller read-buttons response).
const N64_BUTTON_A: u16 = 0x8000;
const N64_BUTTON_B: u16 = 0x4000;
const N64_BUTTON_START: u16 = 0x1000;
const N64_DPAD_DOWN: u16 = 0x0400;

/// Closed, ROM-agnostic controller input schedule for deterministic boot capture.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum BootInputScheduleV1 {
    /// V1 default: port 0 always neutral (`[0, 0, 0, 0]`).
    #[default]
    Neutral,
    /// Deterministic VI-field-indexed pulse schedule on controller port 0:
    /// neutral warm-up for fields `0..60`, then 30-field slots with 4-field
    /// button presses and 26 neutral fields in a 10-slot repeating cadence
    /// (`START`, `A`, `START`, `A`, `START`, `A`, `START`, `A`, `B`, neutral),
    /// with centered analog stick.
    TitleAdvanceV1,
    /// Repeat START, A, A, A without backing out of a nested menu.
    MenuConfirmV1,
    /// Also step down once per cycle, on the D-pad and analog stick together.
    MenuNavigateV1,
    /// Advance the intro, dwell, then try different stick depths before confirming.
    AnalogMenuV1,
}

impl BootInputScheduleV1 {
    pub const fn is_neutral(&self) -> bool {
        matches!(self, Self::Neutral)
    }

    /// Stable identity shared by the evaluator and field probe digests.
    pub const fn identity_tag(self) -> u8 {
        match self {
            Self::Neutral => 0,
            Self::TitleAdvanceV1 => 1,
            Self::MenuConfirmV1 => 2,
            Self::MenuNavigateV1 => 3,
            Self::AnalogMenuV1 => 4,
        }
    }

    /// Four-byte Joybus standard-controller read-data response (`[button_hi,
    /// button_lo, stick_x, stick_y]`) for port 0 at zero-based `vi_field`.
    pub const fn port0_read_data_response(self, vi_field: u32) -> [u8; 4] {
        match self {
            Self::Neutral => [0; 4],
            Self::TitleAdvanceV1 => title_advance_v1_port0_response(vi_field),
            Self::MenuConfirmV1 | Self::MenuNavigateV1 => {
                const WARMUP: u32 = 60;
                const SLOT: u32 = 24;
                const PULSE: u32 = 8;
                if vi_field < WARMUP || (vi_field - WARMUP) % SLOT >= PULSE {
                    return [0; 4];
                }
                let slot = (vi_field - WARMUP) / SLOT;
                let navigate = matches!(self, Self::MenuNavigateV1);
                let (buttons, y) = match slot % if navigate { 6 } else { 4 } {
                    0 => (N64_BUTTON_START, 0),
                    2 if navigate => (N64_DPAD_DOWN, -80_i8),
                    _ => (N64_BUTTON_A, 0),
                };
                let [hi, lo] = buttons.to_be_bytes();
                [hi, lo, 0, y as u8]
            }
            Self::AnalogMenuV1 => analog_menu_v1_port0_response(vi_field),
        }
    }
}

const TITLE_ADVANCE_V1_WARMUP_FIELDS: u32 = 60;
const TITLE_ADVANCE_V1_SLOT_FIELDS: u32 = 30;
const TITLE_ADVANCE_V1_PULSE_FIELDS: u32 = 4;

const fn title_advance_v1_port0_response(vi_field: u32) -> [u8; 4] {
    if vi_field < TITLE_ADVANCE_V1_WARMUP_FIELDS {
        return [0; 4];
    }
    let offset = vi_field - TITLE_ADVANCE_V1_WARMUP_FIELDS;
    let phase = offset % TITLE_ADVANCE_V1_SLOT_FIELDS;
    if phase >= TITLE_ADVANCE_V1_PULSE_FIELDS {
        return [0; 4];
    }
    let slot = (offset / TITLE_ADVANCE_V1_SLOT_FIELDS) % 10;
    let button = match slot {
        0 | 2 | 4 | 6 => N64_BUTTON_START,
        1 | 3 | 5 | 7 => N64_BUTTON_A,
        8 => N64_BUTTON_B,
        _ => 0,
    };
    let [bhi, blo] = button.to_be_bytes();
    [bhi, blo, 0, 0]
}

const fn analog_menu_v1_port0_response(vi_field: u32) -> [u8; 4] {
    const WARMUP: u32 = 60;
    const SLOT: u32 = 24;
    const PULSE: u32 = 8;
    const ADVANCE: u32 = 408;
    const DWELL: u32 = 56;
    const CONFIRM: [u8; 4] = [0x80, 0, 0, 0];
    if vi_field < WARMUP || (vi_field - WARMUP) % SLOT >= PULSE {
        return [0; 4];
    }
    let slot = (vi_field - WARMUP) / SLOT;
    if slot < ADVANCE {
        return match slot % 2 {
            0 => [0x10, 0, 0, 0],
            _ => CONFIRM,
        };
    }
    if slot < ADVANCE + DWELL {
        return [0; 4];
    }
    // Each trial ends with a fresh A edge and four idle slots for transitions.
    const DEPTHS: [u32; 6] = [0, 4, 4, 3, 2, 1];
    const CYCLE_SLOTS: u32 = {
        let mut len = 0;
        let mut i = 0;
        while i < DEPTHS.len() {
            len += DEPTHS[i] + 5;
            i += 1;
        }
        len
    };
    let mut phase = (slot - ADVANCE - DWELL) % CYCLE_SLOTS;
    let mut i = 0;
    while i < DEPTHS.len() {
        let depth = DEPTHS[i];
        if phase < depth {
            return [0, 0, 0, (-80i8) as u8];
        }
        if phase == depth {
            return CONFIRM;
        }
        if phase < depth + 5 {
            return [0; 4];
        }
        phase -= depth + 5;
        i += 1;
    }
    unreachable!()
}

/// Closed capture clock: how many retired guest instructions make one VI field.
/// The same rate times the AI FIFO, so VI and audio interrupts keep one ratio.
/// Neither value is a hardware claim (docs/HARDWARE-AMBIGUITY.md, 69).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum BootCaptureViCadenceV2 {
    /// V1 default: 33,600 instructions per VI field (2,016,000 per second).
    /// Omitted in JSON.
    #[default]
    Legacy33600,
    /// 250,000 instructions per VI field (15,000,000 per second), bound by V2
    /// receipts only.
    Realistic250k,
}

impl BootCaptureViCadenceV2 {
    pub const fn is_legacy(&self) -> bool {
        matches!(self, Self::Legacy33600)
    }

    pub const fn instructions_per_vi_field(self) -> u32 {
        match self {
            Self::Legacy33600 => 33_600,
            Self::Realistic250k => 250_000,
        }
    }

    pub const fn insts_per_sec(self) -> u64 {
        self.instructions_per_vi_field() as u64 * 60
    }

    /// `VI_CURRENT` (even half-line of 525) after `retired` instructions: one
    /// sweep per VI field at every cadence.
    const fn vi_current_line(self, retired: u32) -> u32 {
        const HALF_LINES_PER_FIELD: u64 = 525;
        let per_field = self.instructions_per_vi_field();
        let phase = (retired % per_field) as u64;
        ((phase * HALF_LINES_PER_FIELD / per_field as u64) as u32) & !1
    }
}

const BOOT_CAPTURE_SENTINEL_RETURN_PC: u32 = 0xffff_fffc;
const BOOT_CAPTURE_INITIAL_SP: u64 = 0xffff_ffff_807f_f000;
const BOOT_CAPTURE_INITIAL_COP0_STATUS: u32 = 0x3400_0000;
/// VR4300 hardware exception vectors and N64 OS low-memory globals (`0x0000..0x0400`).
const LOW_MEM_EXCEPTION_PAGE_END: u32 = 0x0400;
const MI_INTR_SP: u32 = 1 << 0;
const MI_INTR_SI: u32 = 1 << 1;
const MI_INTR_AI: u32 = 1 << 2;
const MI_INTR_VI: u32 = 1 << 3;
const MI_INTR_PI: u32 = 1 << 4;
const MI_INTR_DP: u32 = 1 << 5;
const AI_DACRATE_MASK: u32 = 0x0000_3fff;
const AI_BITRATE_MASK: u32 = 0x0000_000f;
/// `DPC_STATUS` command-buffer-ready bit, matching live `fn64-runtime`'s
/// `DPC_STATUS_CBUF_READY` (`crates/fn64-runtime/src/device/fabric_ops.rs`).
const DPC_STATUS_CBUF_READY: u32 = 1 << 7;
const RDRAM_WORDS: usize = RDRAM_LEN / 4;
const BITMAP_LEN: usize = RDRAM_WORDS / 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootCaptureConfigV1 {
    pub instruction_budget: u32,
    pub rsp_launch_policy: RspLaunchPolicyV1,
    pub input_schedule: BootInputScheduleV1,
    pub vi_cadence: BootCaptureViCadenceV2,
}

impl BootCaptureConfigV1 {
    pub const fn stop_at_first_launch(instruction_budget: u32) -> Self {
        Self {
            instruction_budget,
            rsp_launch_policy: RspLaunchPolicyV1::StopAtFirstLaunch,
            input_schedule: BootInputScheduleV1::Neutral,
            vi_cadence: BootCaptureViCadenceV2::Legacy33600,
        }
    }

    pub const fn complete_modeled_tasks(instruction_budget: u32) -> Self {
        Self {
            instruction_budget,
            rsp_launch_policy: RspLaunchPolicyV1::CompleteModeledTasks,
            input_schedule: BootInputScheduleV1::Neutral,
            vi_cadence: BootCaptureViCadenceV2::Legacy33600,
        }
    }

    pub const fn with_input_schedule(mut self, input_schedule: BootInputScheduleV1) -> Self {
        self.input_schedule = input_schedule;
        self
    }

    pub const fn with_vi_cadence(mut self, vi_cadence: BootCaptureViCadenceV2) -> Self {
        self.vi_cadence = vi_cadence;
        self
    }

    /// Whether a receipt of this capture must use
    /// [`BOOT_CAPTURE_RECEIPT_SCHEMA_V2`].
    pub const fn requires_v2_receipt(&self) -> bool {
        matches!(self.rsp_launch_policy, RspLaunchPolicyV1::AsyncGraphicsV1)
            || !self.input_schedule.is_neutral()
            || !self.vi_cadence.is_legacy()
    }

    /// ` /TitleAdvanceV1/Realistic250k`-style suffix naming every non-default
    /// V2 parameter; empty for a V1 configuration.
    fn v2_parameter_suffix(&self) -> String {
        let mut suffix = String::new();
        if !self.input_schedule.is_neutral() {
            suffix.push_str(&format!("/{:?}", self.input_schedule));
        }
        if !self.vi_cadence.is_legacy() {
            suffix.push_str(&format!("/{:?}", self.vi_cadence));
        }
        suffix
    }
}

impl Default for BootCaptureConfigV1 {
    fn default() -> Self {
        Self::stop_at_first_launch(DEFAULT_BOOT_CAPTURE_INSTRUCTION_BUDGET)
    }
}

/// What boot capture does when the guest launches an RSP task.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RspLaunchPolicyV1 {
    /// SP DMA or a task launch ends capture (or faults loudly when nothing
    /// outside `boot` has materialized yet).
    #[default]
    StopAtFirstLaunch,
    /// Graphics and audio tasks complete through the capture-only RSP model
    /// (`#765e`); see `boot_capture/rsp_task_model.rs`.
    CompleteModeledTasks,
    /// Separate SP and DP deadlines for graphics. Audio remains synchronous.
    AsyncGraphicsV1,
}

impl RspLaunchPolicyV1 {
    pub const fn identity_tag(self) -> u8 {
        match self {
            Self::StopAtFirstLaunch => 0,
            Self::CompleteModeledTasks => 1,
            Self::AsyncGraphicsV1 => 2,
        }
    }

    pub fn is_stop_at_first_launch(&self) -> bool {
        *self == Self::StopAtFirstLaunch
    }
}

/// Capture attempts in preference order. Stopping at the first RSP launch is
/// tried before the RSP model, and the smaller budget before the larger,
/// because a longer run can reach a later overwrite or fault that an earlier
/// stop avoids (measured on the `OutsideAllMappings` set, `#765e`).
pub const BOOT_CAPTURE_LADDER_V1: [BootCaptureConfigV1; 4] = [
    BootCaptureConfigV1::stop_at_first_launch(20_000_000),
    BootCaptureConfigV1::stop_at_first_launch(200_000_000),
    BootCaptureConfigV1::complete_modeled_tasks(20_000_000),
    BootCaptureConfigV1::complete_modeled_tasks(200_000_000),
];

/// Scripted title-advance rungs tried strictly after all V1 `Neutral` rungs
/// fail or leave unresolved `OutsideAllMappings` targets.
pub const BOOT_CAPTURE_SCRIPTED_LADDER_V2: [BootCaptureConfigV1; 2] = [
    BootCaptureConfigV1::complete_modeled_tasks(20_000_000)
        .with_input_schedule(BootInputScheduleV1::TitleAdvanceV1),
    BootCaptureConfigV1::complete_modeled_tasks(200_000_000)
        .with_input_schedule(BootInputScheduleV1::TitleAdvanceV1),
];

/// `Realistic250k` rungs tried strictly after the V1 and scripted rungs fail or
/// leave unresolved `OutsideAllMappings` targets. `Neutral` comes first because
/// a held button can itself skip a load.
pub const BOOT_CAPTURE_CADENCE_LADDER_V2: [BootCaptureConfigV1; 2] = [
    BootCaptureConfigV1::complete_modeled_tasks(200_000_000)
        .with_vi_cadence(BootCaptureViCadenceV2::Realistic250k),
    BootCaptureConfigV1::complete_modeled_tasks(200_000_000)
        .with_input_schedule(BootInputScheduleV1::TitleAdvanceV1)
        .with_vi_cadence(BootCaptureViCadenceV2::Realistic250k),
];

/// Only after the shorter legacy attempts still leave unmapped transfers.
pub const BOOT_CAPTURE_ANALOG_LADDER_V2: [BootCaptureConfigV1; 1] = [BootCaptureConfigV1 {
    instruction_budget: 420_000_000,
    rsp_launch_policy: RspLaunchPolicyV1::AsyncGraphicsV1,
    input_schedule: BootInputScheduleV1::AnalogMenuV1,
    vi_cadence: BootCaptureViCadenceV2::Legacy33600,
}];

/// Longer menu runs follow the analog attempt. A repeating START and A
/// sequence can stay on the default item indefinitely.
pub const BOOT_CAPTURE_MENU_LADDER_V2: [BootCaptureConfigV1; 2] = [
    BootCaptureConfigV1::complete_modeled_tasks(800_000_000)
        .with_input_schedule(BootInputScheduleV1::MenuConfirmV1)
        .with_vi_cadence(BootCaptureViCadenceV2::Realistic250k),
    BootCaptureConfigV1::complete_modeled_tasks(1_200_000_000)
        .with_input_schedule(BootInputScheduleV1::MenuNavigateV1)
        .with_vi_cadence(BootCaptureViCadenceV2::Realistic250k),
];

/// All V1 rungs, followed by scripted inputs, cadence changes and menu navigation.
pub const BOOT_CAPTURE_LADDER_V2: [BootCaptureConfigV1; 11] = [
    BOOT_CAPTURE_LADDER_V1[0],
    BOOT_CAPTURE_LADDER_V1[1],
    BOOT_CAPTURE_LADDER_V1[2],
    BOOT_CAPTURE_LADDER_V1[3],
    BOOT_CAPTURE_SCRIPTED_LADDER_V2[0],
    BOOT_CAPTURE_SCRIPTED_LADDER_V2[1],
    BOOT_CAPTURE_CADENCE_LADDER_V2[0],
    BOOT_CAPTURE_CADENCE_LADDER_V2[1],
    BOOT_CAPTURE_ANALOG_LADDER_V2[0],
    BOOT_CAPTURE_MENU_LADDER_V2[0],
    BOOT_CAPTURE_MENU_LADDER_V2[1],
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootCaptureBankV1 {
    pub bank: String,
    pub va_start: u32,
    pub va_end: u32,
    pub physical_start: u32,
    pub bytes_sha256: String,
    pub bytes: Vec<u8>,
    pub seed_roots: Vec<u32>,
    /// Separates banks that hold the same addresses at different times: banks
    /// of one generation are disjoint. Not a timeline, because an image loaded
    /// again keeps its number.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub generation: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootCaptureRunSnapshotV1 {
    pub normalized_rom_sha256: String,
    pub instruction_budget: u32,
    pub retired_instructions: u32,
    #[serde(default, skip_serializing_if = "RspLaunchPolicyV1::is_stop_at_first_launch")]
    pub rsp_launch_policy: RspLaunchPolicyV1,
    /// Accepted modeled launches, including work still pending at the budget boundary.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub rsp_modeled_tasks: u32,
    /// Deterministic port-0 input schedule (omitted for V1 `Neutral`).
    #[serde(default, skip_serializing_if = "BootInputScheduleV1::is_neutral")]
    pub input_schedule: BootInputScheduleV1,
    /// Capture clock (omitted for V1 `Legacy33600`).
    #[serde(default, skip_serializing_if = "BootCaptureViCadenceV2::is_legacy")]
    pub vi_cadence: BootCaptureViCadenceV2,
    /// Captured banks whose executed bytes were overwritten before the run ended.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub superseded_banks: u32,
    pub banks: Vec<BootCaptureBankV1>,
}

fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootCaptureReceiptV1 {
    pub schema: String,
    pub normalized_rom_sha256: String,
    pub instruction_budget: u32,
    pub retired_instructions: u32,
    /// Receipts using the capture-only RSP model are rejected by readers that
    /// predate these fields.
    #[serde(default, skip_serializing_if = "RspLaunchPolicyV1::is_stop_at_first_launch")]
    pub rsp_launch_policy: RspLaunchPolicyV1,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub rsp_modeled_tasks: u32,
    /// Deterministic port-0 input schedule; omitted in V1 `Neutral` receipts
    /// and required in V2 scripted-input receipts.
    #[serde(default, skip_serializing_if = "BootInputScheduleV1::is_neutral")]
    pub input_schedule: BootInputScheduleV1,
    /// Capture clock; omitted in `Legacy33600` receipts, and V2 whenever it is
    /// anything else.
    #[serde(default, skip_serializing_if = "BootCaptureViCadenceV2::is_legacy")]
    pub vi_cadence: BootCaptureViCadenceV2,
    /// Captured banks whose executed bytes were overwritten before the run ended.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub superseded_banks: u32,
    pub deterministic_runs: u32,
    pub banks: Vec<BootCaptureBankV1>,
}

impl BootCaptureReceiptV1 {
    /// True when any captured bank was superseded during capture or belongs to
    /// a generation past 0, requiring generational catalog composition instead
    /// of flat resident-bank admission.
    pub fn is_generational(&self) -> bool {
        self.superseded_banks != 0 || self.banks.iter().any(|bank| bank.generation != 0)
    }

    /// The capture configuration this receipt claims and admission replays.
    pub const fn config(&self) -> BootCaptureConfigV1 {
        BootCaptureConfigV1 {
            instruction_budget: self.instruction_budget,
            rsp_launch_policy: self.rsp_launch_policy,
            input_schedule: self.input_schedule,
            vi_cadence: self.vi_cadence,
        }
    }

    /// True when captured banks MUST enter the guarded generation catalog
    /// (`GenerationTopologyV1` + `BackedPrecompiledGenerationCatalogV1`) rather
    /// than flat resident-bank admission: because boot capture observed
    /// generational replacement (`is_generational()`), or because any V2
    /// parameter was used. A non-neutral input schedule loads banks only after
    /// live user input, and a non-legacy cadence reaches loads on a clock the
    /// live runtime does not share. Asynchronous graphics also uses a capture-only clock.
    pub fn requires_guarded_catalog_admission(&self) -> bool {
        self.is_generational() || self.config().requires_v2_receipt()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BootCaptureError {
    #[error("two-run boot capture diverged: {reason}")]
    NonDeterministicCapture { reason: String },
    #[error("unsupported boot-capture receipt schema {actual:?}; expected {BOOT_CAPTURE_RECEIPT_SCHEMA_V1:?} or {BOOT_CAPTURE_RECEIPT_SCHEMA_V2:?}")]
    UnsupportedSchema { actual: String },
    #[error("boot-capture receipt schema {schema:?} is inconsistent with RSP policy {rsp_launch_policy:?}, input schedule {input_schedule:?} and VI cadence {vi_cadence:?}")]
    InconsistentInputScheduleSchema {
        schema: String,
        rsp_launch_policy: RspLaunchPolicyV1,
        input_schedule: BootInputScheduleV1,
        vi_cadence: BootCaptureViCadenceV2,
    },
    #[error("boot-capture receipt requires deterministic_runs >= 2, got {actual}")]
    InsufficientDeterministicRuns { actual: u32 },
    #[error("invalid lowercase SHA-256 in {field}: {value:?}")]
    InvalidSha256 { field: &'static str, value: String },
    #[error("boot-capture receipt ROM SHA-256 {actual} does not match normalized ROM {expected}")]
    RomIdentityMismatch { expected: String, actual: String },
    #[error("invalid boot-capture instruction budget {instruction_budget} (retired {retired_instructions})")]
    InvalidInstructionBudget {
        instruction_budget: u32,
        retired_instructions: u32,
    },
    #[error("boot capture materialized zero executable banks outside {BOOT_BANK:?}")]
    NoCapturedBanks,
    #[error("boot capture depends on cold SP memory no measured IPL3 establishes: {detail}")]
    ColdSpDependentCapture { detail: String },
    #[error("boot capture depends on cartridge save contents: {detail}")]
    SaveDependentCapture { detail: String },
    #[error("boot capture depends on DPC addresses a modeled graphics task would have set: {detail}")]
    ModeledDpcDependentCapture { detail: String },
    #[error("boot capture depends on SP DMA address readback a modeled task would have changed: {detail}")]
    ModeledSpReadbackDependentCapture { detail: String },
    #[error("boot capture save device refused: {detail}")]
    SaveDeviceRefused { detail: String },
    #[error("boot capture RSP task model refused at guest PC 0x{pc:08x}: {detail}")]
    RspTaskModelRefused { pc: u32, detail: String },
    #[error("boot-capture receipt claims {rsp_modeled_tasks} modeled RSP task(s) under {policy:?}")]
    InconsistentRspModelAccounting {
        policy: RspLaunchPolicyV1,
        rsp_modeled_tasks: u32,
    },
    #[error("every boot-capture ladder attempt failed: {}", attempts.join("; "))]
    LadderExhausted { attempts: Vec<String> },
    #[error("invalid captured bank name {bank:?}: {reason}")]
    InvalidBankName { bank: String, reason: String },
    #[error("captured bank may not use reserved name {BOOT_BANK:?}")]
    ReservedBootBankName,
    #[error("captured banks must be strictly sorted without duplicates; saw {previous:?} before {current:?}")]
    UnsortedOrDuplicateBankName { previous: String, current: String },
    #[error("captured bank {bank:?} is empty or has inverted virtual range [0x{va_start:08x}, 0x{va_end:08x})")]
    EmptyOrInvertedBank {
        bank: String,
        va_start: u32,
        va_end: u32,
    },
    #[error("captured bank {bank:?} has unaligned geometry (va=[0x{va_start:08x}, 0x{va_end:08x}), physical_start=0x{physical_start:08x}, byte_len={byte_len})")]
    UnalignedBankGeometry {
        bank: String,
        va_start: u32,
        va_end: u32,
        physical_start: u32,
        byte_len: usize,
    },
    #[error("captured bank {bank:?} byte length {byte_len} disagrees with VA span [0x{va_start:08x}, 0x{va_end:08x})")]
    BankLengthMismatch {
        bank: String,
        va_start: u32,
        va_end: u32,
        byte_len: usize,
    },
    #[error("captured bank {bank:?} physical span [0x{physical_start:08x}, +0x{byte_len:x}) exceeds 8 MiB RDRAM")]
    OutOfRdramPhysicalSpan {
        bank: String,
        physical_start: u32,
        byte_len: u32,
    },
    #[error("captured bank {bank:?} SHA-256 mismatch: expected {expected}, computed {actual}")]
    BankDigestMismatch {
        bank: String,
        expected: String,
        actual: String,
    },
    #[error("captured bank {bank:?} must declare at least one seed root")]
    EmptySeedRoots { bank: String },
    #[error("captured bank {bank:?} seed root 0x{root:08x} is not 4-byte aligned")]
    UnalignedSeedRoot { bank: String, root: u32 },
    #[error("captured bank {bank:?} seed root 0x{root:08x} lies outside [0x{va_start:08x}, 0x{va_end:08x})")]
    SeedRootOutsideBank {
        bank: String,
        root: u32,
        va_start: u32,
        va_end: u32,
    },
    #[error("captured bank {bank:?} seed roots must be strictly ascending without duplicates")]
    UnsortedOrDuplicateSeedRoots { bank: String },
    #[error("captured banks {first:?} and {second:?} overlap in physical RDRAM")]
    OverlappingPhysicalSpans { first: String, second: String },
    #[error("captured banks {first:?} and {second:?} overlap in virtual address space")]
    OverlappingVirtualSpans { first: String, second: String },
    #[error("ROM image cannot seed an initial boot bank: {reason}")]
    InvalidBootGeometry { reason: String },
    #[error("boot capture faulted at guest PC 0x{pc:08x}: {detail}")]
    ExecutionFault { pc: u32, detail: String },
    #[error("boot capture PI DMA [cart=0x{cart_addr:08x}, dram=0x{dram_phys:x}, len=0x{len:x}) is out of bounds or targets an unmodeled window")]
    InvalidPiDma {
        cart_addr: u32,
        dram_phys: u32,
        len: u32,
    },
    #[error("instruction at physical RDRAM word 0x{physical_address:08x} overwrote itself during boot capture")]
    CapturedCodeOverwrittenDuringBoot { physical_address: u32 },
    #[error("boot capture exceeds the {cap:?} generation cap at physical 0x{physical_address:08x}")]
    GenerationCapExceeded {
        cap: GenerationCap,
        physical_address: u32,
    },
    #[error("boot-capture receipt claims {superseded_banks} superseded bank(s) across {bank_count} captured bank(s)")]
    InvalidSupersededBankCount {
        superseded_banks: u32,
        bank_count: usize,
    },
    #[error("generational captured bank {bank:?} physical span [0x{physical_start:08x}, 0x{physical_end:08x}) aliases resident {BOOT_BANK:?} physical span [0x{boot_physical_start:08x}, 0x{boot_physical_end:08x}){}", format_optional_trim_refusal(.trim_refusal))]
    GenerationalBootPhysicalAlias {
        bank: String,
        physical_start: u32,
        physical_end: u32,
        boot_physical_start: u32,
        boot_physical_end: u32,
        trim_refusal: Option<BootTailTrimRefusal>,
    },
    #[error("guest attempted to execute unwritten non-boot physical RDRAM word 0x{physical_address:08x} at PC 0x{pc:08x}")]
    ExecutedUnwrittenRdram { pc: u32, physical_address: u32 },
    #[error("physical RDRAM word 0x{physical_address:08x} executed at competing virtual PCs 0x{first_va:08x} and 0x{second_va:08x}")]
    AliasedVirtualExecution {
        physical_address: u32,
        first_va: u32,
        second_va: u32,
    },
    #[error("captured bank {bank:?} collides with an existing proven bank in FactDb")]
    BankAlreadyExists { bank: String },
    #[error("captured bank {bank:?} [0x{va_start:08x}, 0x{va_end:08x}) overlaps existing proven bank {existing_bank:?} [0x{existing_va_start:08x}, 0x{existing_va_end:08x})")]
    OverlapsProvenBank {
        bank: String,
        va_start: u32,
        va_end: u32,
        existing_bank: String,
        existing_va_start: u32,
        existing_va_end: u32,
    },
    #[error("re-deriving captured bank {bank:?} from normalized ROM failed: {detail}")]
    RederivationFailed { bank: String, detail: String },
    #[error("captured bank {bank:?} bytes disagree with deterministic ROM re-derivation")]
    RederivationMismatch { bank: String },
    #[error("boot capture could not derive authoritative boot bank roots (ambiguous osCreateThread or callback analysis error)")]
    BootAuthorityRootDerivationFailed,
    #[error("fact conclusion failed while admitting captured bank {bank:?}: {detail}")]
    FactAdmission { bank: String, detail: String },
    #[error("live RDRAM slice for {bank:?} has {actual} bytes; expected {expected}")]
    LiveVerificationLengthMismatch {
        bank: String,
        expected: usize,
        actual: usize,
    },
    #[error("live RDRAM SHA-256 {actual} for {bank:?} disagrees with expected {expected}")]
    LiveVerificationDigestMismatch {
        bank: String,
        expected: String,
        actual: String,
    },
}

fn format_optional_trim_refusal(refusal: &Option<BootTailTrimRefusal>) -> String {
    match refusal {
        Some(reason) => format!(" (boot-tail trim refused: {reason})"),
        None => String::new(),
    }
}

/// Verify bit-exact agreement between two independent deterministic boot-capture
/// runs and emit a sealed [`BootCaptureReceiptV1`].
pub fn verify_two_run_boot_capture(
    run1: &BootCaptureRunSnapshotV1,
    run2: &BootCaptureRunSnapshotV1,
) -> Result<BootCaptureReceiptV1, BootCaptureError> {
    if run1.normalized_rom_sha256 != run2.normalized_rom_sha256 {
        return Err(BootCaptureError::NonDeterministicCapture {
            reason: format!(
                "normalized_rom_sha256 differed ({:?} vs {:?})",
                run1.normalized_rom_sha256, run2.normalized_rom_sha256
            ),
        });
    }
    if run1.instruction_budget != run2.instruction_budget {
        return Err(BootCaptureError::NonDeterministicCapture {
            reason: format!(
                "instruction_budget differed ({} vs {})",
                run1.instruction_budget, run2.instruction_budget
            ),
        });
    }
    if run1.retired_instructions != run2.retired_instructions {
        return Err(BootCaptureError::NonDeterministicCapture {
            reason: format!(
                "retired_instructions differed ({} vs {})",
                run1.retired_instructions, run2.retired_instructions
            ),
        });
    }
    if run1.rsp_launch_policy != run2.rsp_launch_policy {
        return Err(BootCaptureError::NonDeterministicCapture {
            reason: format!(
                "rsp_launch_policy differed ({:?} vs {:?})",
                run1.rsp_launch_policy, run2.rsp_launch_policy
            ),
        });
    }
    if run1.rsp_launch_policy.is_stop_at_first_launch() && run1.rsp_modeled_tasks != 0 {
        return Err(BootCaptureError::InconsistentRspModelAccounting {
            policy: run1.rsp_launch_policy,
            rsp_modeled_tasks: run1.rsp_modeled_tasks,
        });
    }
    if run1.rsp_modeled_tasks != run2.rsp_modeled_tasks {
        return Err(BootCaptureError::NonDeterministicCapture {
            reason: format!(
                "rsp_modeled_tasks differed ({} vs {})",
                run1.rsp_modeled_tasks, run2.rsp_modeled_tasks
            ),
        });
    }
    if run1.input_schedule != run2.input_schedule {
        return Err(BootCaptureError::NonDeterministicCapture {
            reason: format!(
                "input_schedule differed ({:?} vs {:?})",
                run1.input_schedule, run2.input_schedule
            ),
        });
    }
    if run1.vi_cadence != run2.vi_cadence {
        return Err(BootCaptureError::NonDeterministicCapture {
            reason: format!(
                "vi_cadence differed ({:?} vs {:?})",
                run1.vi_cadence, run2.vi_cadence
            ),
        });
    }
    if run1.superseded_banks != run2.superseded_banks {
        return Err(BootCaptureError::NonDeterministicCapture {
            reason: format!(
                "superseded_banks differed ({} vs {})",
                run1.superseded_banks, run2.superseded_banks
            ),
        });
    }
    if run1.banks.len() != run2.banks.len() {
        return Err(BootCaptureError::NonDeterministicCapture {
            reason: format!(
                "captured bank count differed ({} vs {})",
                run1.banks.len(),
                run2.banks.len()
            ),
        });
    }
    for (index, (b1, b2)) in run1.banks.iter().zip(&run2.banks).enumerate() {
        if b1.bank != b2.bank
            || b1.va_start != b2.va_start
            || b1.va_end != b2.va_end
            || b1.physical_start != b2.physical_start
            || b1.generation != b2.generation
        {
            return Err(BootCaptureError::NonDeterministicCapture {
                reason: format!(
                    "bank[{index}] geometry differed ({:?}@0x{:08x}..0x{:08x}/pa=0x{:08x} vs {:?}@0x{:08x}..0x{:08x}/pa=0x{:08x})",
                    b1.bank,
                    b1.va_start,
                    b1.va_end,
                    b1.physical_start,
                    b2.bank,
                    b2.va_start,
                    b2.va_end,
                    b2.physical_start,
                ),
            });
        }
        let computed_sha1 = sha256_hex(&b1.bytes);
        let computed_sha2 = sha256_hex(&b2.bytes);
        if b1.bytes != b2.bytes || computed_sha1 != computed_sha2 || b1.bytes_sha256 != b2.bytes_sha256 {
            return Err(BootCaptureError::NonDeterministicCapture {
                reason: format!(
                    "bank {:?} bytes/SHA-256 diverged between run 1 ({computed_sha1}) and run 2 ({computed_sha2})",
                    b1.bank
                ),
            });
        }
        if b1.seed_roots != b2.seed_roots {
            return Err(BootCaptureError::NonDeterministicCapture {
                reason: format!(
                    "bank {:?} seed_roots diverged ({:?} vs {:?})",
                    b1.bank, b1.seed_roots, b2.seed_roots
                ),
            });
        }
    }

    validate_sha256_hex("normalized_rom_sha256", &run1.normalized_rom_sha256)?;
    if run1.instruction_budget == 0 || run1.retired_instructions > run1.instruction_budget {
        return Err(BootCaptureError::InvalidInstructionBudget {
            instruction_budget: run1.instruction_budget,
            retired_instructions: run1.retired_instructions,
        });
    }
    validate_captured_banks(&run1.banks)?;
    validate_superseded_bank_count(run1.superseded_banks, run1.banks.len())?;

    let config = BootCaptureConfigV1 {
        instruction_budget: run1.instruction_budget,
        rsp_launch_policy: run1.rsp_launch_policy,
        input_schedule: run1.input_schedule,
        vi_cadence: run1.vi_cadence,
    };
    let schema = if !config.requires_v2_receipt() {
        BOOT_CAPTURE_RECEIPT_SCHEMA_V1
    } else {
        BOOT_CAPTURE_RECEIPT_SCHEMA_V2
    };
    Ok(BootCaptureReceiptV1 {
        schema: schema.to_owned(),
        normalized_rom_sha256: run1.normalized_rom_sha256.clone(),
        instruction_budget: run1.instruction_budget,
        retired_instructions: run1.retired_instructions,
        rsp_launch_policy: run1.rsp_launch_policy,
        rsp_modeled_tasks: run1.rsp_modeled_tasks,
        input_schedule: run1.input_schedule,
        vi_cadence: run1.vi_cadence,
        superseded_banks: run1.superseded_banks,
        deterministic_runs: 2,
        banks: run1.banks.clone(),
    })
}

/// Validate a [`BootCaptureReceiptV1`] against a [`NormalizedRom`] before
/// admitting any bank or seed root into discovery.
pub fn validate_boot_capture_receipt(
    receipt: &BootCaptureReceiptV1,
    rom: &NormalizedRom,
) -> Result<(), BootCaptureError> {
    match (receipt.schema.as_str(), receipt.config().requires_v2_receipt()) {
        (BOOT_CAPTURE_RECEIPT_SCHEMA_V1, false) | (BOOT_CAPTURE_RECEIPT_SCHEMA_V2, true) => {}
        (BOOT_CAPTURE_RECEIPT_SCHEMA_V1 | BOOT_CAPTURE_RECEIPT_SCHEMA_V2, _) => {
            return Err(BootCaptureError::InconsistentInputScheduleSchema {
                schema: receipt.schema.clone(),
                rsp_launch_policy: receipt.rsp_launch_policy,
                input_schedule: receipt.input_schedule,
                vi_cadence: receipt.vi_cadence,
            });
        }
        _ => {
            return Err(BootCaptureError::UnsupportedSchema {
                actual: receipt.schema.clone(),
            });
        }
    }
    if receipt.deterministic_runs < 2 {
        return Err(BootCaptureError::InsufficientDeterministicRuns {
            actual: receipt.deterministic_runs,
        });
    }
    validate_sha256_hex("normalized_rom_sha256", &receipt.normalized_rom_sha256)?;
    if receipt.normalized_rom_sha256 != rom.sha256 {
        return Err(BootCaptureError::RomIdentityMismatch {
            expected: rom.sha256.clone(),
            actual: receipt.normalized_rom_sha256.clone(),
        });
    }
    if receipt.instruction_budget == 0
        || receipt.retired_instructions > receipt.instruction_budget
    {
        return Err(BootCaptureError::InvalidInstructionBudget {
            instruction_budget: receipt.instruction_budget,
            retired_instructions: receipt.retired_instructions,
        });
    }
    if receipt.rsp_launch_policy.is_stop_at_first_launch() && receipt.rsp_modeled_tasks != 0 {
        return Err(BootCaptureError::InconsistentRspModelAccounting {
            policy: receipt.rsp_launch_policy,
            rsp_modeled_tasks: receipt.rsp_modeled_tasks,
        });
    }
    validate_captured_banks(&receipt.banks)?;
    validate_superseded_bank_count(receipt.superseded_banks, receipt.banks.len())
}

/// Verify at play time that a live RDRAM slice matches a build-time
/// [`BootCaptureBankV1`]'s SHA-256 commitment before entering compiled static
/// Rust for that bank.
pub fn verify_live_rdram_against_boot_capture_bank(
    bank: &BootCaptureBankV1,
    live_bytes: &[u8],
) -> Result<(), BootCaptureError> {
    let expected_len = bank.bytes.len();
    if live_bytes.len() != expected_len {
        return Err(BootCaptureError::LiveVerificationLengthMismatch {
            bank: bank.bank.clone(),
            expected: expected_len,
            actual: live_bytes.len(),
        });
    }
    let actual_sha256 = sha256_hex(live_bytes);
    if actual_sha256 != bank.bytes_sha256 {
        return Err(BootCaptureError::LiveVerificationDigestMismatch {
            bank: bank.bank.clone(),
            expected: bank.bytes_sha256.clone(),
            actual: actual_sha256,
        });
    }
    Ok(())
}

/// Cold SP word, save byte, post-graphics-task DPC address word, and post-task
/// SP DMA readback words of the canonical run, and the ones a contrast run
/// substitutes. None is a hardware claim: a capture whose code/CFG/roots differ
/// between them is refused (docs/HARDWARE-AMBIGUITY.md, 59), and any
/// fill-dependent non-code `.bss`/data words are trimmed before receipt
/// publication. Each address contrast word is masked to its hardware
/// width/alignment (`DPC_ADDR_MASK = 0x00ff_fff8`, `SP_MEM_ADDR` `0x1ff8`,
/// `SP_DRAM_ADDR` `0x00ff_fff8`) and distinct so multi-input contrasts cannot
/// cancel via equality or XOR.
const COLD_SP_FILL: u32 = 0;
const COLD_SP_CONTRAST_FILL: u32 = 0xa5a5_5a5a;
const SAVE_FILL: u8 = 0xff;
const SAVE_CONTRAST_FILL: u8 = 0x5a;
const MODELED_DPC_ADDR_FILL: u32 = 0;
const MODELED_DPC_ADDR_CONTRAST_FILL: u32 = 0x005a_5a58;
const MODELED_SP_MEM_ADDR_FILL: u32 = 0;
const MODELED_SP_MEM_ADDR_CONTRAST_FILL: u32 = 0x15a8;
const MODELED_SP_DRAM_ADDR_FILL: u32 = 0;
const MODELED_SP_DRAM_ADDR_CONTRAST_FILL: u32 = 0x00a5_3c98;

/// Which fill each unestablished input takes in one run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RunFills {
    cold_sp: u32,
    save: u8,
    modeled_dpc: u32,
    modeled_sp_mem: u32,
    modeled_sp_dram: u32,
}

impl RunFills {
    const CANONICAL: Self = Self {
        cold_sp: COLD_SP_FILL,
        save: SAVE_FILL,
        modeled_dpc: MODELED_DPC_ADDR_FILL,
        modeled_sp_mem: MODELED_SP_MEM_ADDR_FILL,
        modeled_sp_dram: MODELED_SP_DRAM_ADDR_FILL,
    };
}

/// The unestablished inputs a run's results depended on, or the ones a contrast
/// run varies.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Unestablished {
    cold_sp: bool,
    save: bool,
    modeled_dpc: bool,
    modeled_sp_readback: bool,
}

impl Unestablished {
    const fn from_mask(mask: u8) -> Self {
        Self {
            cold_sp: (mask & 0b0001) != 0,
            save: (mask & 0b0010) != 0,
            modeled_dpc: (mask & 0b0100) != 0,
            modeled_sp_readback: (mask & 0b1000) != 0,
        }
    }

    /// All 15 non-empty subsets ordered by subset size (singles, pairs,
    /// triples, then all four): single-axis contrasts run first for exact
    /// attribution, and combinations catch cancellations between inputs.
    const CONTRASTS: [Self; 15] = [
        // Singles
        Self::from_mask(0b0001),
        Self::from_mask(0b0010),
        Self::from_mask(0b0100),
        Self::from_mask(0b1000),
        // Pairs
        Self::from_mask(0b0011),
        Self::from_mask(0b0101),
        Self::from_mask(0b1001),
        Self::from_mask(0b0110),
        Self::from_mask(0b1010),
        Self::from_mask(0b1100),
        // Triples
        Self::from_mask(0b0111),
        Self::from_mask(0b1011),
        Self::from_mask(0b1101),
        Self::from_mask(0b1110),
        // All four
        Self::from_mask(0b1111),
    ];

    fn covers(self, other: Self) -> bool {
        (self.cold_sp || !other.cold_sp)
            && (self.save || !other.save)
            && (self.modeled_dpc || !other.modeled_dpc)
            && (self.modeled_sp_readback || !other.modeled_sp_readback)
    }

    fn contrast_fills(self) -> RunFills {
        RunFills {
            cold_sp: if self.cold_sp {
                COLD_SP_CONTRAST_FILL
            } else {
                COLD_SP_FILL
            },
            save: if self.save {
                SAVE_CONTRAST_FILL
            } else {
                SAVE_FILL
            },
            modeled_dpc: if self.modeled_dpc {
                MODELED_DPC_ADDR_CONTRAST_FILL
            } else {
                MODELED_DPC_ADDR_FILL
            },
            modeled_sp_mem: if self.modeled_sp_readback {
                MODELED_SP_MEM_ADDR_CONTRAST_FILL
            } else {
                MODELED_SP_MEM_ADDR_FILL
            },
            modeled_sp_dram: if self.modeled_sp_readback {
                MODELED_SP_DRAM_ADDR_CONTRAST_FILL
            } else {
                MODELED_SP_DRAM_ADDR_FILL
            },
        }
    }

    fn refusal(self, detail: String) -> BootCaptureError {
        if self.modeled_sp_readback {
            BootCaptureError::ModeledSpReadbackDependentCapture { detail }
        } else if self.modeled_dpc {
            BootCaptureError::ModeledDpcDependentCapture { detail }
        } else if self.save {
            BootCaptureError::SaveDependentCapture { detail }
        } else {
            BootCaptureError::ColdSpDependentCapture { detail }
        }
    }
}

struct IsolatedRun {
    vector_saves: Vec<VectorSave>,
    snapshot: BootCaptureRunSnapshotV1,
    read: Unestablished,
    /// Per-bank non-boot instruction VAs executed during the run.
    executed_vas_by_bank: BTreeMap<String, BTreeSet<u32>>,
    /// Physical RDRAM words written by the canonical run ONLY (never mutated by
    /// contrast reruns so fill-independence and reconciliation checks remain
    /// isolated to canonical writes).
    guest_written: WordBitmap,
    /// Conservative write/fetch observation unioned across canonical + contrast
    /// reruns for downstream guarded-unmapped-exit admission.
    observation: BootCaptureObservationV1,
    /// Highest physical RDRAM word executed as original IPL3 `DirectBootBank` code.
    boot_executed_max_pa: Option<u32>,
    /// Coalesced half-open `[va_start, va_end)` intervals inside `boot_va` where
    /// guest writes mutated cold IPL3 ROM bytes and leading prefix trimming
    /// (live or superseded) discarded those words before sealing the bank.
    /// Conservatively unioned across contrast runs so admission always proves
    /// zero overlap with resident `boot` code, entries, branches, or tables.
    trimmed_in_boot_overwrites: Vec<(u32, u32)>,
}

/// Physical RDRAM write and fetch observations gathered during a verified
/// deterministic boot-capture replay (conservatively unioned across any
/// contrast reruns). In-memory only — never serialized into receipt JSON.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootCaptureObservationV1 {
    guest_written: WordBitmap,
    guest_executed: WordBitmap,
    /// True if any step executed a branch/jump inside a delay slot (a runtime
    /// jump chain) or retired more instructions than `fast_run.instruction_slice()`,
    /// meaning additional instruction fetches may have occurred outside the
    /// per-step fetched slice. Forces guarded-unmapped-exit admission to fail
    /// closed.
    unobservable_jump_chain_fetch: bool,
}

impl BootCaptureObservationV1 {
    /// Construct an observation from explicit word-aligned physical RDRAM
    /// addresses (primarily for synthetic closure tests).
    pub fn from_observed_phys_words(written_phys: &[u32], executed_phys: &[u32]) -> Self {
        let mut guest_written = WordBitmap::new();
        for &pa in written_phys {
            if pa.is_multiple_of(4) && pa < MAX_BOOT_CAPTURE_RDRAM_BYTES {
                guest_written.set((pa >> 2) as usize);
            }
        }
        let mut guest_executed = WordBitmap::new();
        for &pa in executed_phys {
            if pa.is_multiple_of(4) && pa < MAX_BOOT_CAPTURE_RDRAM_BYTES {
                guest_executed.set((pa >> 2) as usize);
            }
        }
        Self {
            guest_written,
            guest_executed,
            unobservable_jump_chain_fetch: false,
        }
    }

    fn union_with(&mut self, other: &Self) {
        self.guest_written.union_with(&other.guest_written);
        self.guest_executed.union_with(&other.guest_executed);
        self.unobservable_jump_chain_fetch |= other.unobservable_jump_chain_fetch;
    }

    /// True if capture encountered a runtime jump chain whose target fetches
    /// sit outside the 2-word fast-run slice. Guarded unmapped exit admission
    /// fails closed whenever this is true.
    pub fn has_unobservable_jump_chain_fetch(&self) -> bool {
        self.unobservable_jump_chain_fetch
    }

    /// True if `pa` was written during capture (or is outside the tracked
    /// `[0x400, 8 MiB)` aligned RDRAM domain — fails closed).
    pub fn was_phys_word_written(&self, pa: u32) -> bool {
        if !pa.is_multiple_of(4)
            || pa < LOW_MEM_EXCEPTION_PAGE_END
            || pa >= MAX_BOOT_CAPTURE_RDRAM_BYTES
        {
            return true;
        }
        self.guest_written.get((pa >> 2) as usize)
    }

    /// True if any aligned word in `[start_pa, end_pa)` was written during
    /// capture (fails closed on unaligned, inverted, or out-of-range bounds).
    pub fn was_phys_range_written(&self, start_pa: u32, end_pa: u32) -> bool {
        if !start_pa.is_multiple_of(4)
            || !end_pa.is_multiple_of(4)
            || start_pa >= end_pa
            || start_pa < LOW_MEM_EXCEPTION_PAGE_END
            || end_pa > MAX_BOOT_CAPTURE_RDRAM_BYTES
        {
            return true;
        }
        let mut pa = start_pa;
        while pa < end_pa {
            if self.guest_written.get((pa >> 2) as usize) {
                return true;
            }
            pa += 4;
        }
        false
    }

    /// True if any aligned word in `[start_pa, end_pa)` was fetched/executed
    /// during capture, or if an unobservable jump-chain fetch occurred (fails
    /// closed on unaligned, inverted, out-of-range, or incomplete-fetch runs).
    pub fn was_phys_range_executed(&self, start_pa: u32, end_pa: u32) -> bool {
        if self.unobservable_jump_chain_fetch
            || !start_pa.is_multiple_of(4)
            || !end_pa.is_multiple_of(4)
            || start_pa >= end_pa
            || end_pa > MAX_BOOT_CAPTURE_RDRAM_BYTES
        {
            return true;
        }
        let mut pa = start_pa;
        while pa < end_pa {
            if self.guest_executed.get((pa >> 2) as usize) {
                return true;
            }
            pa += 4;
        }
        false
    }
}

/// Rerun a capture that read unestablished state with contrast fills, and
/// refuse it unless every rerun captures byte-identical banks or proves
/// identical code/CFGs/roots/executed-VAs with differing words strictly in
/// guest-written non-code `.bss`/data (which is then trimmed/split out of
/// `canonical` before receipt publication). Retirement counts may differ.
/// Returns `Ok(true)` if any bank was trimmed/split out of `canonical`.
fn require_fill_independence(
    rom: &NormalizedRom,
    config: BootCaptureConfigV1,
    canonical: &mut IsolatedRun,
) -> Result<bool, BootCaptureError> {
    let mut read = canonical.read;
    let mut done = Vec::new();
    let mut pending = None;
    let mut accumulated_diffs: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
    let mut first_diff_vary: BTreeMap<String, Unestablished> = BTreeMap::new();
    // A contrast run can take a path that reads another unestablished input,
    // so check again after each run. Every contrast run compares against the
    // original untrimmed `canonical` while accumulating differing non-code
    // words; trimming happens once after all required subsets pass.
    loop {
        let mut required = Unestablished::CONTRASTS
            .into_iter()
            .filter(|vary| read.covers(*vary) && !done.contains(vary));
        let Some(vary) = required.next() else {
            break;
        };
        // A newly discovered single can precede an already finished pair.
        // Keep at most one result in reserve, including its possible failure.
        let result = match pending.take() {
            Some((axis, result)) if axis == vary => result,
            Some(deferred) => {
                pending = Some(deferred);
                let [one] = capture_workers(rom, config, [vary.contrast_fills()]);
                one
            }
            None => match required.next() {
                Some(next) => {
                    let [one, two] = capture_workers(
                        rom,
                        config,
                        [vary.contrast_fills(), next.contrast_fills()],
                    );
                    pending = Some((next, two));
                    one
                }
                None => {
                    let [one] = capture_workers(rom, config, [vary.contrast_fills()]);
                    one
                }
            },
        };
        done.push(vary);
        let contrast = match worker_result(result) {
            Ok(run) => run,
            Err(error) => {
                contrast::emit_contrast_run_error_diagnostic(canonical, vary, &error);
                return Err(vary.refusal(format!("the contrast run failed: {error}")));
            }
        };
        if canonical.vector_saves != contrast.vector_saves {
            return Err(vary.refusal("exception vector saves differ".into()));
        }
        contrast::verify_contrast_and_collect_diffs(
            canonical,
            &contrast,
            vary,
            &mut accumulated_diffs,
            &mut first_diff_vary,
        )?;
        // Conservatively union write/fetch observations into the separate
        // guarded-exit observation ONLY; keep `canonical.guest_written` strictly
        // isolated to the canonical run so contrast-only writes can never leak
        // into `contrast.rs` or `reconcile.rs`.
        canonical.observation.union_with(&contrast.observation);
        // Preserve the conservative max executed original `boot` PA across
        // contrast runs so a contrast path executing higher in `boot` still
        // bounds both capture-time and downstream static tail trims.
        canonical.boot_executed_max_pa = match (
            canonical.boot_executed_max_pa,
            contrast.boot_executed_max_pa,
        ) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        if !contrast.trimmed_in_boot_overwrites.is_empty() {
            canonical.trimmed_in_boot_overwrites = merge_va_intervals(
                &canonical.trimmed_in_boot_overwrites,
                &contrast.trimmed_in_boot_overwrites,
            );
        }
        read.cold_sp |= contrast.read.cold_sp;
        read.save |= contrast.read.save;
        read.modeled_dpc |= contrast.read.modeled_dpc;
        read.modeled_sp_readback |= contrast.read.modeled_sp_readback;
    }
    contrast::trim_contrast_dependent_data(canonical, &accumulated_diffs, &first_diff_vary)
}

/// Execute the deterministic early-boot capture pass TWICE from fresh `Rdram`
/// and `RecompContext` instances and verify bit-exact SHA-256 agreement.
pub fn run_deterministic_boot_capture(
    rom: &NormalizedRom,
    config: BootCaptureConfigV1,
) -> Result<BootCaptureReceiptV1, BootCaptureError> {
    warn_if_ipl3_stores_unmeasured(rom);
    two_run_boot_capture(rom, config)
}

fn two_run_boot_capture(
    rom: &NormalizedRom,
    config: BootCaptureConfigV1,
) -> Result<BootCaptureReceiptV1, BootCaptureError> {
    two_run_boot_capture_with_trace(rom, config).map(|(receipt, _)| receipt)
}

fn two_run_boot_capture_with_trace(
    rom: &NormalizedRom,
    config: BootCaptureConfigV1,
) -> Result<(BootCaptureReceiptV1, IsolatedRun), BootCaptureError> {
    let [first, second] = capture_workers(rom, config, [RunFills::CANONICAL; 2]);
    let mut run1 = worker_result(first)?;
    let run2 = worker_result(second)?;
    let receipt = verify_two_run_boot_capture(&run1.snapshot, &run2.snapshot)?;
    if run1.executed_vas_by_bank != run2.executed_vas_by_bank
        || run1.vector_saves != run2.vector_saves
        || run1.guest_written.words != run2.guest_written.words
        || run1.observation != run2.observation
        || run1.boot_executed_max_pa != run2.boot_executed_max_pa
        || run1.trimmed_in_boot_overwrites != run2.trimmed_in_boot_overwrites
    {
        return Err(BootCaptureError::NonDeterministicCapture {
            reason:
                "executed VAs, guest-written/observation bitmaps, trimmed in-boot overwrites, or boot_executed_max_pa diverged between runs"
                    .to_owned(),
        });
    }
    let trimmed = require_fill_independence(rom, config, &mut run1)?;
    let receipt = if trimmed {
        verify_two_run_boot_capture(&run1.snapshot, &run1.snapshot)?
    } else {
        receipt
    };
    Ok((receipt, run1))
}

fn resolve_rom_tv_type(rom_bytes: &[u8]) -> TvType {
    rom_bytes
        .get(0x3e)
        .copied()
        .and_then(|code| TvType::from_destination_code(code).ok().flatten())
        .unwrap_or(TvType::Ntsc)
}

/// Once per capture entry point, not per run: the seeded words are a property
/// of the ROM, so every run and rung of one capture shares the same gap.
fn warn_if_ipl3_stores_unmeasured(rom: &NormalizedRom) {
    let tv_type = resolve_rom_tv_type(&rom.bytes);
    let ipl_globals = IplBootGlobals::cold(tv_type, Ipl3Build::identify(&rom.bytes));
    if let Some(warning) = ipl_globals.unmeasured_store_warning() {
        eprintln!("{warning}");
    }
}

/// Run [`run_deterministic_boot_capture`] for each rung in order and return
/// the first receipt; every failure is reported if none succeeds.
pub fn run_boot_capture_ladder(
    rom: &NormalizedRom,
    rungs: &[BootCaptureConfigV1],
) -> Result<BootCaptureReceiptV1, BootCaptureError> {
    warn_if_ipl3_stores_unmeasured(rom);
    let mut attempts = Vec::with_capacity(rungs.len());
    for &config in rungs {
        match two_run_boot_capture(rom, config) {
            Ok(receipt) => return Ok(receipt),
            Err(error) => {
                attempts.push(format!(
                    "{:?}@{}{}: {error}",
                    config.rsp_launch_policy,
                    config.instruction_budget,
                    config.v2_parameter_suffix()
                ));
            }
        }
    }
    Err(BootCaptureError::LadderExhausted { attempts })
}

/// Admit every bank of a validated [`BootCaptureReceiptV1`] into `facts` via
/// content-free [`EvaluatedImageReceiptV1`] (`DeterministicBootCaptureV1`)
/// backing and authoritative entry claims.
///
/// Replays the full two-run deterministic capture and verifies exact canonical
/// receipt equality (geometry, bytes, digests, seed roots, retirement count,
/// generation numbers, and superseded count) BEFORE mutating `facts`, so
/// tampered or non-reproducible receipts fail atomically with zero partial
/// fact publication.
///
/// When a captured bank overlaps one or more pre-existing proven banks in
/// `facts`, reconciliation verifies physical backing compatibility and exact
/// code/CFG agreement over the intersection (failing closed with
/// [`BootCaptureError::OverlapsProvenBank`] on any disagreement over a
/// non-swappable proven bank), promotes unreconciled swappable-overlay overlaps
/// to guarded catalog admission (`requires_guarded_catalog = true`), and
/// publishes reconciled/trimmed captured spans. Any guarded-catalog capture
/// that aliases resident `boot` physical memory fails closed with
/// [`BootCaptureError::GenerationalBootPhysicalAlias`].
pub fn admit_boot_capture_receipt(
    rom: &NormalizedRom,
    facts: &mut FactDb,
    receipt: &BootCaptureReceiptV1,
) -> Result<Vec<EvaluatedImageReceiptV1>, BootCaptureError> {
    admit_boot_capture_receipt_reconciled(rom, facts, receipt).map(|admission| {
        admission
            .admitted_banks
            .into_iter()
            .map(|entry| entry.evaluated_receipt)
            .collect()
    })
}

/// Like [`admit_boot_capture_receipt`], returning the reconciled
/// [`BootCaptureBankV1`]s actually published into `facts` alongside the names
/// of existing proven banks that reconciled overlapping regions.
pub fn admit_boot_capture_receipt_reconciled(
    rom: &NormalizedRom,
    facts: &mut FactDb,
    receipt: &BootCaptureReceiptV1,
) -> Result<BootCaptureAdmissionV1, BootCaptureError> {
    admit_with_pi(rom, facts, receipt, false).map(|(admission, _)| admission)
}

/// Replay a capture before deriving complementary physical PI generations.
/// The returned recipes must be composed with every capture in a backed catalog.
pub fn admit_boot_capture_with_pi_generations(
    rom: &NormalizedRom,
    facts: &mut FactDb,
    receipt: &BootCaptureReceiptV1,
) -> Result<BootCaptureAdmissionV1, BootCaptureError> {
    admit_with_pi(rom, facts, receipt, true).map(|(admission, _)| admission)
}

/// Retain the verified replay for pack emission in this preparation only.
/// The cache is populated from the fresh replay, never from the input receipt.
pub fn admit_boot_capture_with_pi_generations_and_cache(
    rom: &NormalizedRom,
    facts: &mut FactDb,
    receipt: &BootCaptureReceiptV1,
) -> Result<(BootCaptureAdmissionV1, MaterializedBackingSpanCacheV1), BootCaptureError> {
    admit_with_pi(rom, facts, receipt, true)
}

fn admit_with_pi(
    rom: &NormalizedRom,
    facts: &mut FactDb,
    receipt: &BootCaptureReceiptV1,
    finite_pi: bool,
) -> Result<(BootCaptureAdmissionV1, MaterializedBackingSpanCacheV1), BootCaptureError> {
    validate_boot_capture_receipt(receipt, rom)?;

    let requires_catalog_admission = receipt.requires_guarded_catalog_admission();
    let geometry = resolve_initial_boot_geometry(rom)?;
    let BootCopyGeometry {
        va_start: boot_va_start,
        phys_start: boot_phys_start,
        copy_len: boot_copy_len,
    } = geometry;
    let boot_va_end = boot_va_start.checked_add(boot_copy_len).ok_or_else(|| {
        BootCaptureError::InvalidBootGeometry {
            reason: "boot virtual span overflow".to_owned(),
        }
    })?;
    let boot_phys_end = boot_phys_start.checked_add(boot_copy_len).ok_or_else(|| {
        BootCaptureError::InvalidBootGeometry {
            reason: "boot physical span overflow".to_owned(),
        }
    })?;

    let existing_images = facts.proven_bank_images();
    for bank in &receipt.banks {
        if existing_images.iter().any(|img| img.bank == bank.bank)
            || facts.conclusion(&format!("bank:{}", bank.bank)).is_some()
        {
            return Err(BootCaptureError::BankAlreadyExists {
                bank: bank.bank.clone(),
            });
        }
    }

    // Full two-run replay & canonical receipt equality check BEFORE any FactDb mutation.
    warn_if_ipl3_stores_unmeasured(rom);
    let (replayed, replay_run) = two_run_boot_capture_with_trace(rom, receipt.config())?;
    if replayed != *receipt {
        return Err(BootCaptureError::RederivationMismatch {
            bank: receipt.banks[0].bank.clone(),
        });
    }

    // These words are live RDRAM instructions, never generation images.
    // The complete, unfiltered receipt above remains the replay authority.
    let filtered;
    let images = if replay_run.vector_saves.is_empty() {
        &receipt.banks
    } else {
        filtered = receipt
            .banks
            .iter()
            .filter(|bank| !replay_run.vector_saves.iter().any(|save| save.covers(bank)))
            .cloned()
            .collect::<Vec<_>>();
        &filtered
    };

    // If any captured bank occupies `boot`'s unexecuted trailing data/BSS span
    // (direct-mapped in-boot-shadow overlay), prove resident `boot` code,
    // entries, CFG, jump tables, and executed words stay strictly below `split`
    // before allowing the unexecuted tail to be trimmed. Any bank that aliases
    // resident `boot` physical memory fails closed with
    // `GenerationalBootPhysicalAlias`.
    let boot_va_overlapping: Vec<&BootCaptureBankV1> = images
        .iter()
        .filter(|bank| bank.va_start < boot_va_end && boot_va_start < bank.va_end)
        .collect();
    let resolve_boot_span = || {
        facts
            .proven_rom_mappings()
            .into_iter()
            .find_map(|fact| {
                let Fact::RomMapping {
                    bank,
                    rom_space: RomAddressSpace::Physical,
                    rom_start,
                    rom_end,
                    va_start,
                    va_end,
                } = fact
                else {
                    return None;
                };
                (bank == BOOT_BANK).then_some(BootRomSpan {
                    rom_start: *rom_start,
                    rom_end: *rom_end,
                    va_start: *va_start,
                    va_end: *va_end,
                })
            })
            .unwrap_or(BootRomSpan {
                rom_start: BOOT_COPY_ROM_START,
                rom_end: BOOT_COPY_ROM_START + boot_copy_len,
                va_start: boot_va_start,
                va_end: boot_va_end,
            })
    };
    let boot_trim_va_end = if boot_va_overlapping.is_empty() {
        if !replay_run.trimmed_in_boot_overwrites.is_empty() {
            let boot_span = resolve_boot_span();
            if let Err(refusal) = validate_resident_boot_overwrites(
                rom,
                facts,
                boot_span,
                &replay_run.trimmed_in_boot_overwrites,
            ) {
                let first = images.first().unwrap_or(&receipt.banks[0]);
                let (ov_start, ov_end) = replay_run.trimmed_in_boot_overwrites[0];
                return Err(BootCaptureError::GenerationalBootPhysicalAlias {
                    bank: first.bank.clone(),
                    physical_start: ov_start & 0x1fff_ffff,
                    physical_end: ov_end & 0x1fff_ffff,
                    boot_physical_start: boot_phys_start,
                    boot_physical_end: boot_phys_end,
                    trim_refusal: Some(refusal),
                });
            }
        }
        None
    } else {
        for bank in &boot_va_overlapping {
            let physical_end = bank.physical_start + (bank.va_end - bank.va_start);
            let same_kseg = (bank.va_start & 0xe000_0000) == (boot_va_start & 0xe000_0000);
            let direct_phys = bank.physical_start == (bank.va_start & 0x1fff_ffff);
            if !same_kseg || !direct_phys {
                return Err(BootCaptureError::GenerationalBootPhysicalAlias {
                    bank: bank.bank.clone(),
                    physical_start: bank.physical_start,
                    physical_end,
                    boot_physical_start: boot_phys_start,
                    boot_physical_end: boot_phys_end,
                    trim_refusal: None,
                });
            }
        }
        let earliest = boot_va_overlapping
            .iter()
            .copied()
            .min_by_key(|bank| bank.va_start)
            .expect("non-empty overlap");
        let split = earliest.va_start;
        let boot_span = resolve_boot_span();
        let overlay_slices: Vec<OverlaySlice<'_>> = images
            .iter()
            .map(|bank| OverlaySlice {
                va_start: bank.va_start,
                bytes: bank.bytes.as_slice(),
            })
            .collect();
        if let Err(refusal) = validate_resident_boot_prefix_trim_with_overwrites(
            rom,
            facts,
            boot_span,
            split,
            replay_run.boot_executed_max_pa,
            &overlay_slices,
            &replay_run.trimmed_in_boot_overwrites,
        ) {
            let physical_end = earliest.physical_start + (earliest.va_end - earliest.va_start);
            return Err(BootCaptureError::GenerationalBootPhysicalAlias {
                bank: earliest.bank.clone(),
                physical_start: earliest.physical_start,
                physical_end,
                boot_physical_start: boot_phys_start,
                boot_physical_end: boot_phys_end,
                trim_refusal: Some(refusal),
            });
        }
        Some(split)
    };

    let effective_boot_phys_end = boot_trim_va_end
        .map_or(boot_phys_end, |split| boot_phys_start + (split - boot_va_start));
    let ensure_boot_physical_immutability =
        |banks: &[BootCaptureBankV1]| -> Result<(), BootCaptureError> {
            for bank in banks {
                let physical_end = bank.physical_start + (bank.va_end - bank.va_start);
                if bank.physical_start < effective_boot_phys_end && boot_phys_start < physical_end
                {
                    return Err(BootCaptureError::GenerationalBootPhysicalAlias {
                        bank: bank.bank.clone(),
                        physical_start: bank.physical_start,
                        physical_end,
                        boot_physical_start: boot_phys_start,
                        boot_physical_end: effective_boot_phys_end,
                        trim_refusal: None,
                    });
                }
            }
            Ok(())
        };

    let use_guarded_catalog_admission =
        requires_catalog_admission || boot_trim_va_end.is_some();
    if use_guarded_catalog_admission {
        ensure_boot_physical_immutability(images)?;
    }

    let mut plan = reconcile::plan_captured_bank_reconciliation(
        rom,
        facts,
        images,
        geometry,
        use_guarded_catalog_admission,
        boot_trim_va_end,
        &replay_run,
    )?;

    // Swappable-overlay promotion (`plan.requires_guarded_catalog`) must still
    // enforce the exact same resident `boot` physical-immutability guard
    // before mutating `facts`.
    let generation = if finite_pi && boot_trim_va_end.is_none() {
        crate::banks::recover_finite_pi(rom, facts, &mut plan.banks_to_publish)
    } else {
        None
    };
    let requires_guarded_catalog =
        use_guarded_catalog_admission || plan.requires_guarded_catalog || generation.is_some();
    if requires_guarded_catalog && !use_guarded_catalog_admission {
        ensure_boot_physical_immutability(&plan.banks_to_publish)?;
    }

    let rom_end = u32::try_from(rom.len()).map_err(|_| BootCaptureError::RederivationFailed {
        bank: receipt.banks[0].bank.clone(),
        detail: "normalized ROM length exceeds u32".to_owned(),
    })?;
    let source = MaterializedImageSourceV1 {
        rom_space: RomAddressSpace::Physical,
        rom_start: 0,
        rom_end,
        cursor: 0,
    };

    // Reuse the just-verified two-run replay snapshot while staging every
    // bank's content-free EvaluatedImageReceiptV1.
    let mut cache = MaterializedBackingSpanCacheV1::default();
    cache.insert_boot_capture_snapshot(BootCaptureRunSnapshotV1 {
        normalized_rom_sha256: replayed.normalized_rom_sha256,
        instruction_budget: replayed.instruction_budget,
        retired_instructions: replayed.retired_instructions,
        rsp_launch_policy: replayed.rsp_launch_policy,
        rsp_modeled_tasks: replayed.rsp_modeled_tasks,
        input_schedule: replayed.input_schedule,
        vi_cadence: replayed.vi_cadence,
        superseded_banks: replayed.superseded_banks,
        banks: replayed.banks,
    });

    // Stage all evaluated-image receipts before publishing any facts to `facts`.
    let mut staged: Vec<(BootCaptureBankV1, EvaluatedImageReceiptV1)> =
        Vec::with_capacity(plan.banks_to_publish.len());
    let is_v2 = receipt.config().requires_v2_receipt();
    for bank in plan.banks_to_publish {
        let byte_len = bank.va_end - bank.va_start;
        let evaluator = if !is_v2 {
            MaterializationEvaluatorV1::DeterministicBootCaptureV1 {
                instruction_budget: receipt.instruction_budget,
                rsp_launch_policy: receipt.rsp_launch_policy,
                physical_start: bank.physical_start,
                byte_len,
                generation: bank.generation,
            }
        } else {
            MaterializationEvaluatorV1::DeterministicBootCaptureV2 {
                instruction_budget: receipt.instruction_budget,
                rsp_launch_policy: receipt.rsp_launch_policy,
                input_schedule: receipt.input_schedule,
                vi_cadence: receipt.vi_cadence,
                physical_start: bank.physical_start,
                byte_len,
                generation: bank.generation,
            }
        };
        let evaluation = evaluate_materialized_image_with_cache_v1(
            rom,
            facts,
            &source,
            &evaluator,
            MaterializedImageLimitsV1::default(),
            Some(&mut cache),
        )
        .map_err(|error| BootCaptureError::RederivationFailed {
            bank: bank.bank.clone(),
            detail: error.to_string(),
        })?;
        if evaluation.bytes() != bank.bytes.as_slice()
            || evaluation.receipt().output_sha256 != bank.bytes_sha256
        {
            return Err(BootCaptureError::RederivationMismatch {
                bank: bank.bank.clone(),
            });
        }
        staged.push((bank, evaluation.receipt().clone()));
    }

    let mut admitted_banks = Vec::with_capacity(staged.len());
    for (bank, evaluated_receipt) in staged {
        let byte_len = bank.va_end - bank.va_start;
        let evaluated_fact = facts.insert(Fact::EvaluatedImage {
            bank: bank.bank.clone(),
            va_start: bank.va_start,
            va_end: bank.va_end,
            receipt: evaluated_receipt.clone(),
        });
        let generation_suffix = if bank.generation == 0 {
            String::new()
        } else {
            format!(", gen {}", bank.generation)
        };
        let (bank_rule, entry_rule, note) = if !is_v2 {
            (
                "deterministic_boot_capture_v1",
                "deterministic_boot_capture_entry_v1",
                format!(
                    "deterministic boot capture v1 ({} runs, budget {} instructions{generation_suffix}): physical [0x{:08x}, 0x{:08x}) -> VA [0x{:08x}, 0x{:08x}), sha256 {}",
                    receipt.deterministic_runs,
                    receipt.instruction_budget,
                    bank.physical_start,
                    bank.physical_start + byte_len,
                    bank.va_start,
                    bank.va_end,
                    bank.bytes_sha256
                ),
            )
        } else {
            (
                "deterministic_boot_capture_v2",
                "deterministic_boot_capture_entry_v2",
                format!(
                    "deterministic boot capture v2 (schedule {:?}, cadence {:?}, {} runs, budget {} instructions{generation_suffix}): physical [0x{:08x}, 0x{:08x}) -> VA [0x{:08x}, 0x{:08x}), sha256 {}",
                    receipt.input_schedule,
                    receipt.vi_cadence,
                    receipt.deterministic_runs,
                    receipt.instruction_budget,
                    bank.physical_start,
                    bank.physical_start + byte_len,
                    bank.va_start,
                    bank.va_end,
                    bank.bytes_sha256
                ),
            )
        };
        let evidence_fact = facts.insert(Fact::Evidence {
            subject: BankAddr::new(&bank.bank, bank.va_start),
            note,
        });
        facts
            .conclude(
                format!("bank:{}", bank.bank),
                ProofState::Proven,
                vec![evaluated_fact, evidence_fact],
                bank_rule,
            )
            .map_err(|error| BootCaptureError::FactAdmission {
                bank: bank.bank.clone(),
                detail: error.to_string(),
            })?;

        for &root_pc in &bank.seed_roots {
            let physical_address = bank.physical_start + (root_pc - bank.va_start);
            let target = BankAddr::new(&bank.bank, root_pc);
            let claim_fact = facts.insert(Fact::FunctionEntryClaim {
                target: target.clone(),
                detector: CandidateDetector::HardwareEntrypoint,
                evidence: FunctionEntryEvidence::DeterministicBootCaptureEntry {
                    physical_address,
                },
                proposed_state: ProofState::Proven,
            });
            facts
                .conclude(
                    function_entry_subject(&target),
                    ProofState::Proven,
                    vec![evaluated_fact, evidence_fact, claim_fact],
                    entry_rule,
                )
                .map_err(|error| BootCaptureError::FactAdmission {
                    bank: bank.bank.clone(),
                    detail: error.to_string(),
                })?;
        }
        admitted_banks.push(AdmittedBootCaptureBankV1 {
            bank,
            evaluated_receipt,
        });
    }

    let admission = BootCaptureAdmissionV1 {
        pi_generations: generation
            .into_iter()
            .map(|proof| proof.publish(facts))
            .collect(),
        admitted_banks,
        reconciled_proven_banks: plan.reconciled_proven_banks,
        boot_trim_va_end,
        boot_executed_max_pa: replay_run.boot_executed_max_pa,
        requires_guarded_catalog,
        observation: replay_run.observation,
    };
    Ok((admission, cache))
}

pub(crate) fn run_verified_boot_capture_snapshot_v1(
    rom: &NormalizedRom,
    config: BootCaptureConfigV1,
) -> Result<BootCaptureRunSnapshotV1, BootCaptureError> {
    let mut run = execute_on_fresh_thread(rom, config, RunFills::CANONICAL)?;
    require_fill_independence(rom, config, &mut run)?;
    Ok(run.snapshot)
}

pub(crate) fn extract_boot_capture_physical_span_v1(
    snapshot: &BootCaptureRunSnapshotV1,
    config: BootCaptureConfigV1,
    physical_start: u32,
    byte_len: u32,
    generation: u32,
) -> Result<Vec<u8>, BootCaptureError> {
    if byte_len == 0 || !physical_start.is_multiple_of(4) || !byte_len.is_multiple_of(4) {
        return Err(BootCaptureError::UnalignedBankGeometry {
            bank: format!("physical@0x{physical_start:08x}"),
            va_start: 0,
            va_end: byte_len,
            physical_start,
            byte_len: byte_len as usize,
        });
    }
    let Some(physical_end) = physical_start.checked_add(byte_len) else {
        return Err(BootCaptureError::OutOfRdramPhysicalSpan {
            bank: format!("physical@0x{physical_start:08x}"),
            physical_start,
            byte_len,
        });
    };
    if physical_end > MAX_BOOT_CAPTURE_RDRAM_BYTES {
        return Err(BootCaptureError::OutOfRdramPhysicalSpan {
            bank: format!("physical@0x{physical_start:08x}"),
            physical_start,
            byte_len,
        });
    }
    for bank in &snapshot.banks {
        // Containment slicing is strictly confined to the requested generation
        // so trimmed sub-spans can never pull bytes from another generation.
        if bank.generation != generation {
            continue;
        }
        let bank_len = bank.va_end - bank.va_start;
        let Some(bank_phys_end) = bank.physical_start.checked_add(bank_len) else {
            continue;
        };
        if bank.physical_start <= physical_start && physical_end <= bank_phys_end {
            let start_off = (physical_start - bank.physical_start) as usize;
            let end_off = start_off + byte_len as usize;
            return Ok(bank.bytes[start_off..end_off].to_vec());
        }
    }
    Err(BootCaptureError::RederivationFailed {
        bank: format!("physical@0x{physical_start:08x}"),
        detail: format!(
            "deterministic boot capture under budget {} ({:?}) did not materialize exact executable physical bank [0x{physical_start:08x}, 0x{physical_end:08x}) at generation {generation}",
            config.instruction_budget, config.rsp_launch_policy
        ),
    })
}

pub(crate) fn rederive_boot_capture_physical_span_v1(
    rom: &NormalizedRom,
    config: BootCaptureConfigV1,
    physical_start: u32,
    byte_len: u32,
    generation: u32,
) -> Result<Vec<u8>, BootCaptureError> {
    if byte_len == 0 || !physical_start.is_multiple_of(4) || !byte_len.is_multiple_of(4) {
        return Err(BootCaptureError::UnalignedBankGeometry {
            bank: format!("physical@0x{physical_start:08x}"),
            va_start: 0,
            va_end: byte_len,
            physical_start,
            byte_len: byte_len as usize,
        });
    }
    let Some(physical_end) = physical_start.checked_add(byte_len) else {
        return Err(BootCaptureError::OutOfRdramPhysicalSpan {
            bank: format!("physical@0x{physical_start:08x}"),
            physical_start,
            byte_len,
        });
    };
    if physical_end > MAX_BOOT_CAPTURE_RDRAM_BYTES {
        return Err(BootCaptureError::OutOfRdramPhysicalSpan {
            bank: format!("physical@0x{physical_start:08x}"),
            physical_start,
            byte_len,
        });
    }
    let snapshot = run_verified_boot_capture_snapshot_v1(rom, config)?;
    extract_boot_capture_physical_span_v1(&snapshot, config, physical_start, byte_len, generation)
}

fn validate_superseded_bank_count(
    superseded_banks: u32,
    bank_count: usize,
) -> Result<(), BootCaptureError> {
    let count = superseded_banks as usize;
    if count > bank_count || count > MAX_TOTAL_GENERATIONS {
        return Err(BootCaptureError::InvalidSupersededBankCount {
            superseded_banks,
            bank_count,
        });
    }
    Ok(())
}

fn validate_captured_banks(banks: &[BootCaptureBankV1]) -> Result<(), BootCaptureError> {
    if banks.is_empty() {
        return Err(BootCaptureError::NoCapturedBanks);
    }

    let mut prev_name: Option<&str> = None;
    // Keyed by generation first: only banks of one generation must be disjoint.
    let mut phys_intervals: Vec<(u32, u32, u32, &str)> = Vec::with_capacity(banks.len());
    let mut va_intervals: Vec<(u32, u32, u32, &str)> = Vec::with_capacity(banks.len());

    for bank in banks {
        if let Err(reason) = BankId::try_new(&bank.bank) {
            return Err(BootCaptureError::InvalidBankName {
                bank: bank.bank.clone(),
                reason,
            });
        }
        if bank.bank == BOOT_BANK {
            return Err(BootCaptureError::ReservedBootBankName);
        }
        if let Some(previous) = prev_name {
            if previous >= bank.bank.as_str() {
                return Err(BootCaptureError::UnsortedOrDuplicateBankName {
                    previous: previous.to_owned(),
                    current: bank.bank.clone(),
                });
            }
        }
        prev_name = Some(&bank.bank);

        if bank.bytes.is_empty() || bank.va_start >= bank.va_end {
            return Err(BootCaptureError::EmptyOrInvertedBank {
                bank: bank.bank.clone(),
                va_start: bank.va_start,
                va_end: bank.va_end,
            });
        }
        if !bank.va_start.is_multiple_of(4)
            || !bank.va_end.is_multiple_of(4)
            || !bank.physical_start.is_multiple_of(4)
            || !bank.bytes.len().is_multiple_of(4)
        {
            return Err(BootCaptureError::UnalignedBankGeometry {
                bank: bank.bank.clone(),
                va_start: bank.va_start,
                va_end: bank.va_end,
                physical_start: bank.physical_start,
                byte_len: bank.bytes.len(),
            });
        }
        let va_len = bank.va_end - bank.va_start;
        if usize::try_from(va_len).ok() != Some(bank.bytes.len()) {
            return Err(BootCaptureError::BankLengthMismatch {
                bank: bank.bank.clone(),
                va_start: bank.va_start,
                va_end: bank.va_end,
                byte_len: bank.bytes.len(),
            });
        }
        let Some(physical_end) = bank.physical_start.checked_add(va_len) else {
            return Err(BootCaptureError::OutOfRdramPhysicalSpan {
                bank: bank.bank.clone(),
                physical_start: bank.physical_start,
                byte_len: va_len,
            });
        };
        if physical_end > MAX_BOOT_CAPTURE_RDRAM_BYTES {
            return Err(BootCaptureError::OutOfRdramPhysicalSpan {
                bank: bank.bank.clone(),
                physical_start: bank.physical_start,
                byte_len: va_len,
            });
        }

        validate_sha256_hex("bytes_sha256", &bank.bytes_sha256)?;
        let actual_sha256 = sha256_hex(&bank.bytes);
        if actual_sha256 != bank.bytes_sha256 {
            return Err(BootCaptureError::BankDigestMismatch {
                bank: bank.bank.clone(),
                expected: bank.bytes_sha256.clone(),
                actual: actual_sha256,
            });
        }

        if bank.seed_roots.is_empty() {
            return Err(BootCaptureError::EmptySeedRoots {
                bank: bank.bank.clone(),
            });
        }
        let mut prev_root: Option<u32> = None;
        for &root in &bank.seed_roots {
            if !root.is_multiple_of(4) {
                return Err(BootCaptureError::UnalignedSeedRoot {
                    bank: bank.bank.clone(),
                    root,
                });
            }
            if root < bank.va_start || root >= bank.va_end {
                return Err(BootCaptureError::SeedRootOutsideBank {
                    bank: bank.bank.clone(),
                    root,
                    va_start: bank.va_start,
                    va_end: bank.va_end,
                });
            }
            if prev_root.is_some_and(|prev| prev >= root) {
                return Err(BootCaptureError::UnsortedOrDuplicateSeedRoots {
                    bank: bank.bank.clone(),
                });
            }
            prev_root = Some(root);
        }

        let name = bank.bank.as_str();
        phys_intervals.push((bank.generation, bank.physical_start, physical_end, name));
        va_intervals.push((bank.generation, bank.va_start, bank.va_end, name));
    }

    phys_intervals.sort_unstable();
    for pair in phys_intervals.windows(2) {
        if pair[0].0 == pair[1].0 && pair[1].1 < pair[0].2 {
            return Err(BootCaptureError::OverlappingPhysicalSpans {
                first: pair[0].3.to_owned(),
                second: pair[1].3.to_owned(),
            });
        }
    }

    va_intervals.sort_unstable();
    for pair in va_intervals.windows(2) {
        if pair[0].0 == pair[1].0 && pair[1].1 < pair[0].2 {
            return Err(BootCaptureError::OverlappingVirtualSpans {
                first: pair[0].3.to_owned(),
                second: pair[1].3.to_owned(),
            });
        }
    }

    check_generation_caps(banks)
}

fn validate_sha256_hex(field: &'static str, value: &str) -> Result<(), BootCaptureError> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(BootCaptureError::InvalidSha256 {
            field,
            value: value.to_owned(),
        });
    }
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Word-aligned physical address within the 8 MiB boot-capture RDRAM window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct RdramPhysAddr(u32);

impl RdramPhysAddr {
    #[inline]
    fn from_word_aligned(raw: u32) -> Option<Self> {
        (raw.is_multiple_of(4) && raw < MAX_BOOT_CAPTURE_RDRAM_BYTES).then_some(Self(raw))
    }

    #[inline]
    const fn get(self) -> u32 {
        self.0
    }

    #[inline]
    const fn word_index(self) -> usize {
        (self.0 >> 2) as usize
    }

    #[inline]
    fn prev_word(self) -> Option<Self> {
        self.0.checked_sub(4).map(Self)
    }
}

/// Half-open `[start, end)` physical RDRAM interval (`start <= end`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PhysicalSpan {
    start: u32,
    end: u32,
}

impl PhysicalSpan {
    #[inline]
    fn try_new(start: u32, end: u32) -> Option<Self> {
        (start <= end && end <= MAX_BOOT_CAPTURE_RDRAM_BYTES).then_some(Self { start, end })
    }

    #[inline]
    const fn contains(self, addr: RdramPhysAddr) -> bool {
        addr.0 >= self.start && addr.0 < self.end
    }

    #[inline]
    const fn byte_len(self) -> u32 {
        self.end - self.start
    }
}

/// Half-open `[start, end)` guest virtual address interval (`start <= end`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VirtualSpan {
    start: u32,
    end: u32,
}

impl VirtualSpan {
    #[inline]
    fn try_new(start: u32, end: u32) -> Option<Self> {
        (start <= end).then_some(Self { start, end })
    }

    #[inline]
    const fn contains(self, va: u32) -> bool {
        va >= self.start && va < self.end
    }
}

/// Paired physical and virtual spans for one extracted captured bank.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CapturedSpanGeometry {
    physical: PhysicalSpan,
    virtual_span: VirtualSpan,
}

/// Backing provenance for a non-`DirectBootBank` instruction word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CapturedWordBacking {
    /// Written by a deterministic guest CPU store, PI DMA, or SI DMA during capture.
    GuestWritten,
    /// Populated by the cold-boot IPL3 1 MiB copy and accessed via a non-boot VA
    /// (e.g., a runtime-installed KUSEG/KSEG2 TLB alias or KSEG1 alias).
    Ipl3BootPhysicalAlias,
    /// Untouched zero RDRAM outside the IPL3 boot copy; executing fails closed.
    Unwritten,
}

/// Classification of one fetched instruction word during boot capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FetchRegion {
    /// Low-memory exception vector / OS globals page (`< 0x0400`).
    LowMemExceptionPage,
    /// Resident IPL3 `boot` bank executed through its direct `[boot_va_start, boot_va_end)` VA.
    DirectBootBank,
    /// Execution outside the direct `boot` VA/PA identity that must become a captured bank.
    CapturedCandidate { backing: CapturedWordBacking },
}

#[derive(Clone, Copy)]
struct BootImageContext<'a> {
    boot_va: VirtualSpan,
    boot_phys: PhysicalSpan,
    boot_rom_bytes: &'a [u8],
    boot_executed: &'a WordBitmap,
    boot_executed_max_pa: Option<u32>,
}

struct BootBackingView<'a> {
    boot_va: VirtualSpan,
    boot_phys: PhysicalSpan,
    boot_rom_bytes: &'a [u8],
    guest_written: &'a WordBitmap,
    boot_executed: &'a WordBitmap,
    boot_executed_max_pa: Option<u32>,
}

impl<'a> BootBackingView<'a> {
    #[inline]
    fn cold_boot_word(&self, word_pa: RdramPhysAddr) -> Option<u32> {
        if !self.boot_phys.contains(word_pa) {
            return None;
        }
        let off = (word_pa.get() - self.boot_phys.start) as usize;
        let bytes = self.boot_rom_bytes.get(off..off + 4)?;
        Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    #[inline]
    fn is_in_boot_shadow_override(
        &self,
        word_pa: RdramPhysAddr,
        live_word: u32,
        continue_in_boot_shadow: bool,
        next_word_is_override: bool,
    ) -> bool {
        if !self.boot_phys.contains(word_pa)
            || self.boot_executed.get(word_pa.word_index())
            || !self.guest_written.get(word_pa.word_index())
        {
            return false;
        }
        self.cold_boot_word(word_pa)
            .is_some_and(|cold| cold != live_word)
            || continue_in_boot_shadow
            || next_word_is_override
    }

    #[inline]
    fn classify_fetch(
        &self,
        word_pc: u32,
        word_pa: RdramPhysAddr,
        live_word: u32,
        continue_in_boot_shadow: bool,
        next_word_is_override: bool,
    ) -> FetchRegion {
        if word_pa.get() < LOW_MEM_EXCEPTION_PAGE_END {
            return FetchRegion::LowMemExceptionPage;
        }
        if self.boot_va.contains(word_pc) && self.boot_phys.contains(word_pa) {
            if self.is_in_boot_shadow_override(
                word_pa,
                live_word,
                continue_in_boot_shadow,
                next_word_is_override,
            ) {
                return FetchRegion::CapturedCandidate {
                    backing: CapturedWordBacking::GuestWritten,
                };
            }
            return FetchRegion::DirectBootBank;
        }
        let backing = if self.guest_written.get(word_pa.word_index()) {
            CapturedWordBacking::GuestWritten
        } else if self.boot_phys.contains(word_pa) {
            CapturedWordBacking::Ipl3BootPhysicalAlias
        } else {
            CapturedWordBacking::Unwritten
        };
        FetchRegion::CapturedCandidate { backing }
    }

    #[inline]
    fn is_backed_for_capture(
        &self,
        word_pa: RdramPhysAddr,
        candidate_va: u32,
        allow_in_boot_va: bool,
    ) -> bool {
        if word_pa.get() < LOW_MEM_EXCEPTION_PAGE_END {
            return false;
        }
        if self.boot_va.contains(candidate_va) {
            allow_in_boot_va
                && self.boot_phys.contains(word_pa)
                && self.guest_written.get(word_pa.word_index())
                && !self.boot_executed.get(word_pa.word_index())
                && self
                    .boot_executed_max_pa
                    .is_none_or(|max_pa| word_pa.get() > max_pa)
        } else {
            self.guest_written.get(word_pa.word_index()) || self.boot_phys.contains(word_pa)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WordBitmap {
    words: Vec<u64>,
}

impl WordBitmap {
    fn new() -> Self {
        Self {
            words: vec![0u64; BITMAP_LEN],
        }
    }

    #[inline]
    fn set(&mut self, word_index: usize) {
        if word_index < RDRAM_WORDS {
            self.words[word_index >> 6] |= 1u64 << (word_index & 63);
        }
    }

    #[inline]
    fn get(&self, word_index: usize) -> bool {
        word_index < RDRAM_WORDS && (self.words[word_index >> 6] & (1u64 << (word_index & 63))) != 0
    }

    fn union_with(&mut self, other: &Self) {
        for (dst, &src) in self.words.iter_mut().zip(&other.words) {
            *dst |= src;
        }
    }
}

/// Byte offset into the cartridge ROM window at physical `0x1000_0000`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RomOffset(u32);

/// Byte offset into the PI Domain 2 save window at physical `0x0800_0000`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Dom2Offset(u32);

/// Byte offset into the PI Domain 1 Address 3 window (`0x1fd0_0000..0x8000_0000`,
/// public N64 Programming Manual §27.1; absent on retail cartridges, returning
/// AD16 open bus).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Dom1Addr3Offset(u32);

/// The device a PI bus address selects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PiBusTarget {
    CartRom(RomOffset),
    Dom2Save(Dom2Offset),
    Dom1Addr3(Dom1Addr3Offset),
}

const PI_SAVE_WINDOW: std::ops::Range<u32> = 0x0800_0000..0x1000_0000;
const PI_ROM_WINDOW: std::ops::Range<u32> = 0x1000_0000..0x1fc0_0000;
const PI_DOM1_ADDR3_WINDOW: std::ops::Range<u32> = PI_DOM1_ADDR3_BASE..0x8000_0000;

impl PiBusTarget {
    /// Decode a PI bus address: the raw `PI_CART_ADDR` latch, or the physical
    /// address a CPU access translated to. The bus has no 29-bit mirrors, so a
    /// latch holding a KSEG address selects nothing and never aliases ROM or
    /// save. `None` is a window this capture refuses (including PIF space and
    /// raw addresses at or above `0x8000_0000`).
    fn decode(address: u32) -> Option<Self> {
        if PI_SAVE_WINDOW.contains(&address) {
            Some(Self::Dom2Save(Dom2Offset(address - PI_SAVE_WINDOW.start)))
        } else if PI_ROM_WINDOW.contains(&address) {
            Some(Self::CartRom(RomOffset(address - PI_ROM_WINDOW.start)))
        } else if PI_DOM1_ADDR3_WINDOW.contains(&address) {
            Some(Self::Dom1Addr3(Dom1Addr3Offset(
                address - PI_DOM1_ADDR3_WINDOW.start,
            )))
        } else {
            None
        }
    }

    /// The target of a `len`-byte DMA from `address`, if the whole range stays
    /// inside that one device window.
    fn decode_transfer(address: u32, len: u32) -> Option<Self> {
        let target = Self::decode(address)?;
        let window = match target {
            Self::CartRom(_) => PI_ROM_WINDOW,
            Self::Dom2Save(_) => PI_SAVE_WINDOW,
            Self::Dom1Addr3(_) => PI_DOM1_ADDR3_WINDOW,
        };
        address
            .checked_add(len)
            .filter(|&end| end <= window.end)
            .map(|_| target)
    }
}

#[derive(Clone, Copy, Debug)]
struct PendingPiDma {
    dram_phys: u32,
    cart_addr: u32,
    len: u32,
    direction: DmaDirection,
}

/// The neutral device profile: the save device inferred from the boot bank's drivers.
#[cfg(test)]
fn boot_device_profile(boot: &[u8], start: u32) -> BootDeviceProfile {
    boot_device_profile_with_header(&[], boot, start)
}

/// The neutral device profile: the save device inferred from the normalized ROM
/// header (when the Advanced Homebrew ROM Header is present) or the boot bank's
/// drivers.
fn boot_device_profile_with_header(rom_header: &[u8], boot: &[u8], start: u32) -> BootDeviceProfile {
    use crate::host_bindings::{
        discover_flash_host_bindings, discover_programmed_io_host_bindings,
        infer_cartridge_save_chip_with_header,
    };

    let words: Vec<_> = boot
        .as_chunks::<4>()
        .0
        .iter()
        .map(|w| u32::from_be_bytes(*w))
        .collect();
    let pio = discover_programmed_io_host_bindings(&words, start);
    let flash = discover_flash_host_bindings(&words, start, &pio);
    let inferred = infer_cartridge_save_chip_with_header(rom_header, &words, start, &flash);
    BootDeviceProfile::for_cartridge_save(inferred.chip.save_type())
}

#[derive(Clone, Copy, Debug)]
struct PendingSiDma {
    dram_phys: u32,
    to_rdram: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PiCartWrite {
    word: u32,
    expires_at: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CaptureAiSlot {
    len: u32,
    started_at: u64,
    /// `deadline == started_at` marks a CONTROL-dormant slot (`AI_CONTROL == 0`);
    /// scheduled slots always have duration >= 1 so deadlines never collide.
    deadline: u64,
}

struct CaptureAiState {
    /// Capture instructions per second of AI playback, from the run's cadence.
    insts_per_sec: u64,
    dram_addr: u32,
    control: u32,
    dacrate: u32,
    bitrate: u32,
    current: Option<CaptureAiSlot>,
    queued: Option<u32>,
}

impl CaptureAiState {
    const fn new(vi_cadence: BootCaptureViCadenceV2) -> Self {
        Self {
            insts_per_sec: vi_cadence.insts_per_sec(),
            dram_addr: 0,
            control: 0,
            dacrate: 0,
            bitrate: 0,
            current: None,
            queued: None,
        }
    }

    fn duration_instructions(&self, len: u32, dacrate: u32) -> u64 {
        const BYTES_PER_STEREO_FRAME: u128 = 4;
        let sample_ticks = (u128::from(len) / BYTES_PER_STEREO_FRAME).max(1);
        let duration = (sample_ticks
            * u128::from(self.insts_per_sec)
            * u128::from(u64::from(dacrate) + 1))
        .div_ceil(u128::from(TvType::Ntsc.vi_clock_hz()));
        u64::try_from(duration.max(1)).expect("AI capture duration fits u64")
    }

    const fn status(&self) -> u32 {
        let mut status = 0;
        if self.control & 1 != 0 {
            status |= AI_STATUS_ENABLED;
        }
        if self.current.is_some() {
            status |= AI_STATUS_BUSY;
        }
        if self.queued.is_some() {
            status |= AI_STATUS_FULL;
        }
        status
    }

    const fn fifo_full(&self) -> bool {
        self.current.is_some() && self.queued.is_some()
    }

    fn advance(&mut self, now: u64) -> bool {
        let mut raise_ai = false;
        while let Some(current) = self.current {
            if current.deadline == current.started_at || now < current.deadline {
                break;
            }
            let completed_at = current.deadline;
            self.current = None;
            let promoted_queued = if let Some(next_len) = self.queued.take() {
                if next_len == 0 || (self.control & 1) != 0 {
                    let duration = self.duration_instructions(next_len, self.dacrate);
                    self.current = Some(CaptureAiSlot {
                        len: next_len,
                        started_at: completed_at,
                        deadline: completed_at.saturating_add(duration),
                    });
                } else {
                    self.current = Some(CaptureAiSlot {
                        len: next_len,
                        started_at: completed_at,
                        deadline: completed_at,
                    });
                }
                true
            } else {
                false
            };
            if current.len != 0 || promoted_queued {
                raise_ai = true;
            }
        }
        raise_ai
    }

    fn remaining_len(&self, now: u64) -> u32 {
        let Some(current) = self.current else {
            return 0;
        };
        if current.len == 0 || self.control & 1 == 0 {
            return current.len;
        }
        let duration = current.deadline.saturating_sub(current.started_at);
        if duration == 0 {
            return current.len;
        }
        let remaining_ticks = current.deadline.saturating_sub(now);
        let remaining = (u128::from(current.len) * u128::from(remaining_ticks))
            .div_ceil(u128::from(duration));
        let aligned = remaining.div_ceil(8) * 8;
        u32::try_from(aligned.min(u128::from(current.len))).expect("AI remaining length fits u32")
    }

    /// Enqueue a masked `AI_LEN` write into the 2-slot FIFO. Returns `true`
    /// when hardware raises `MI_INTR_AI` immediately (masked-zero onto an empty FIFO).
    fn enqueue(&mut self, len: u32, now: u64) -> bool {
        if self.fifo_full() {
            return false;
        }
        if self.current.is_some() {
            self.queued = Some(len);
            return false;
        }
        if len == 0 {
            let duration = self.duration_instructions(0, self.dacrate);
            self.current = Some(CaptureAiSlot {
                len: 0,
                started_at: now,
                deadline: now.saturating_add(duration),
            });
            return true;
        }
        if self.control & 1 != 0 {
            let duration = self.duration_instructions(len, self.dacrate);
            self.current = Some(CaptureAiSlot {
                len,
                started_at: now,
                deadline: now.saturating_add(duration),
            });
        } else {
            self.current = Some(CaptureAiSlot {
                len,
                started_at: now,
                deadline: now,
            });
        }
        false
    }

    fn write_control(&mut self, value: u32, now: u64) {
        let requested = value & 1;
        if requested == self.control {
            return;
        }
        if requested == 1 {
            if let Some(current) = self.current {
                if current.deadline == current.started_at {
                    let duration = self.duration_instructions(current.len, self.dacrate);
                    self.current = Some(CaptureAiSlot {
                        len: current.len,
                        started_at: now,
                        deadline: now.saturating_add(duration),
                    });
                }
            }
        } else if let Some(current) = self.current {
            if current.len != 0 && current.deadline != current.started_at {
                let remaining = self.remaining_len(now);
                self.current = Some(CaptureAiSlot {
                    len: remaining,
                    started_at: now,
                    deadline: now,
                });
            }
        }
        self.control = requested;
    }

    fn write_dacrate(&mut self, dacrate: u32, now: u64) {
        if dacrate == self.dacrate {
            return;
        }
        if let Some(current) = self.current {
            if current.deadline != current.started_at {
                let remaining = self.remaining_len(now);
                let duration = self.duration_instructions(remaining, dacrate);
                self.current = Some(CaptureAiSlot {
                    len: remaining,
                    started_at: now,
                    deadline: now.saturating_add(duration),
                });
            }
        }
        self.dacrate = dacrate;
    }
}

fn initial_pi_domain1_timing(rom_bytes: &[u8]) -> PiDomainTiming {
    let Some(header) = rom_bytes.get(..4) else {
        return PiDomainTiming::default();
    };
    let raw = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    if raw != 0x8037_1240 {
        return PiDomainTiming::default();
    }
    PiDomainTiming {
        latency: raw as u8,
        pulse_width: (raw >> 8) as u8,
        page_size: ((raw >> 16) & 0x0f) as u8,
        release: ((raw >> 20) & 0x03) as u8,
    }
}

struct CaptureThreadState {
    rom_bytes: Vec<u8>,
    guest_written: WordBitmap,
    written_low_mem_words: [bool; (LOW_MEM_EXCEPTION_PAGE_END / 4) as usize],
    unit_written_words: Vec<u32>,
    pi_dram_addr: u32,
    pi_cart_addr: u32,
    pi_domain1: PiDomainTiming,
    pi_domain2: PiDomainTiming,
    cart_write: Option<PiCartWrite>,
    pending_pi_dma: Option<PendingPiDma>,
    si_dram_addr: u32,
    pending_si_dma: Option<PendingSiDma>,
    ai: CaptureAiState,
    mi_intr: u32,
    mi_intr_mask: u32,
    vi_current: u32,
    sp_pc: u32,
    rsp_launch_policy: RspLaunchPolicyV1,
    sp_regs: SpRegisterFile,
    sp_scratchpad: SpScratchpad,
    rsp_model_fault: Option<RspModelFault>,
    pif_ram: [u8; 64],
    hit_rsp_or_rdp_launch: bool,
    boot_va_start: u32,
    boot_copy_len: u32,
    /// Discovered on the first device access that needs it.
    device_profile: Option<BootDeviceProfile>,
    dom2: Option<BootCaptureDom2>,
    save_fill: u8,
    dom2_fault: Option<String>,
    modeled_dpc_fill: u32,
    modeled_dpc_read: bool,
    modeled_sp_mem_fill: u32,
    modeled_sp_dram_fill: u32,
    modeled_sp_readback_read: bool,
    /// Retired instructions, the clock FlashRAM, PI write-latch, and AI deadlines run on.
    now: u64,
}

fn pi_open_bus_word(low: u32) -> u32 {
    let half = low & 0xffff;
    (half << 16) | half
}

fn canonical_direct_kseg_low(vaddr: u64) -> Option<u32> {
    let upper = vaddr >> 32;
    let low = vaddr as u32;
    if (upper == 0 || upper == u32::MAX as u64) && (0x8000_0000..0xc000_0000).contains(&low) {
        Some(low)
    } else {
        None
    }
}

fn is_boot_capture_mmio_addr(vaddr: u64) -> bool {
    let Some(low) = canonical_direct_kseg_low(vaddr) else {
        return false;
    };
    let phys = low & 0x1fff_ffff;
    // Unpopulated RDRAM above 8 MiB (Expansion Pak probe window)
    (0x0080_0000..0x03f0_0000).contains(&phys)
        // RDRAM config, SP DMEM/IMEM and its mirrors, and RCP MMIO
        || (0x03f0_0000..0x0490_0000).contains(&phys)
        // Absent N64DD ASIC (PI_DOM2_ADDR1) and IPL ROM (PI_DOM1_ADDR1)
        || (0x0500_0000..0x0800_0000).contains(&phys)
        // Cartridge save storage (PI_DOM2_ADDR2)
        || (0x0800_0000..0x1000_0000).contains(&phys)
        // PIF RAM
        || (0x1fc0_07c0..0x1fc0_0800).contains(&phys)
        // Absent PI_DOM1_ADDR3 (IS-Viewer / devkit)
        || (0x1fd0_0000..=0x1fff_ffff).contains(&phys)
}

/// SP DMEM then IMEM, 8 KiB that repeats up to `0x0404_0000`
/// (docs/HARDWARE-AMBIGUITY.md, "Instruction fetch from unbacked physical
/// ranges").
fn sp_memory_word_index(phys: u32) -> Option<usize> {
    (0x0400_0000..0x0404_0000)
        .contains(&phys)
        .then(|| ((phys & 0x1fff) >> 2) as usize)
}

/// The PI bus answers a word from any halfword; see `lane_word_address` in
/// fn64-cpu-runtime. Everything else takes the aligned word.
fn is_boot_capture_word_start(phys: u32) -> bool {
    let on_pi_bus = phys >= 0x0500_0000 && !(0x1fc0_0000..0x1fd0_0000).contains(&phys);
    phys.is_multiple_of(if on_pi_bus { 2 } else { 4 })
}

impl CaptureThreadState {
    fn apply_sp_effect(&mut self, effect: rsp_task_model::SpStatusWriteEffect) {
        if effect.clear_sp_interrupt {
            self.mi_intr &= !MI_INTR_SP;
        }
        if effect.raise_sp_interrupt {
            self.mi_intr |= MI_INTR_SP;
        }
        if effect.raise_dp_interrupt {
            self.mi_intr |= MI_INTR_DP;
        }
    }

    fn device_profile(&mut self) -> BootDeviceProfile {
        let start = BOOT_COPY_ROM_START as usize;
        *self.device_profile.get_or_insert_with(|| {
            boot_device_profile_with_header(
                &self.rom_bytes,
                &self.rom_bytes[start..start + self.boot_copy_len as usize],
                self.boot_va_start,
            )
        })
    }

    /// Run `access` on the save device, building it on first use. A refusal is
    /// recorded so the faulting instruction can name it.
    fn with_dom2<T>(
        &mut self,
        access: impl FnOnce(&mut BootCaptureDom2, Cycles) -> Result<T, fn64_abi::BootDom2Error>,
    ) -> Result<T, String> {
        let now = Cycles::new(self.now);
        let result = match &mut self.dom2 {
            Some(dom2) => access(dom2, now),
            None => {
                let profile = self.device_profile();
                BootCaptureDom2::new(profile, self.save_fill)
                    .and_then(|dom2| access(self.dom2.insert(dom2), now))
            }
        };
        result.map_err(|error| {
            let detail = error.to_string();
            self.dom2_fault = Some(detail.clone());
            detail
        })
    }

    fn expire_cart_write(&mut self) {
        if self
            .cart_write
            .is_some_and(|pending| pending.expires_at <= self.now)
        {
            self.cart_write = None;
        }
    }

    fn post_cart_write(&mut self, word: u32) {
        self.expire_cart_write();
        if self.cart_write.is_none() {
            let duration = RcpPiTiming::direct_word_read_cycles(self.pi_domain1);
            let expires_at = self.now.saturating_add(duration);
            self.cart_write = Some(PiCartWrite { word, expires_at });
        }
    }

    fn take_cart_write(&mut self) -> Option<u32> {
        self.expire_cart_write();
        self.cart_write.take().map(|pending| pending.word)
    }

    fn advance_ai(&mut self) {
        if self.ai.advance(self.now) {
            self.mi_intr |= MI_INTR_AI;
        }
    }

    fn read_cartridge_word(&mut self, rom_offset: u32, low: u32) -> Option<u32> {
        if let Some(word) = self.take_cart_write() {
            return Some(word);
        }
        let start = usize::try_from(rom_offset).ok()?;
        if start >= self.rom_bytes.len() {
            // Completely beyond populated mask ROM: AD16 repeated-halfword open-bus
            // (partial EOF straddles still fault loudly via `None`).
            return Some(pi_open_bus_word(low));
        }
        let end = start.checked_add(4)?;
        let bytes = self.rom_bytes.get(start..end)?;
        Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn record_write(&mut self, physical_offset: u32, len: u32) {
        if len == 0 || physical_offset >= MAX_BOOT_CAPTURE_RDRAM_BYTES {
            return;
        }
        let first_word = (physical_offset >> 2) as usize;
        let last_byte = physical_offset
            .saturating_add(len)
            .saturating_sub(1)
            .min(MAX_BOOT_CAPTURE_RDRAM_BYTES - 1);
        let last_word = (last_byte >> 2) as usize;
        for word_idx in first_word..=last_word {
            let phys = (word_idx as u32) * 4;
            if phys < LOW_MEM_EXCEPTION_PAGE_END {
                self.written_low_mem_words[word_idx] = true;
                continue;
            }
            self.unit_written_words.push(phys);
            self.guest_written.set(word_idx);
        }
    }

    fn mmio_read_word(&mut self, vaddr: u64) -> Option<u32> {
        let low = canonical_direct_kseg_low(vaddr)?;
        let phys = low & 0x1fff_ffff;
        if !is_boot_capture_word_start(phys) {
            return None;
        }
        if (0x0080_0000..0x03f0_0000).contains(&phys) {
            return Some(0);
        }
        if let Some(idx) = sp_memory_word_index(phys) {
            // RSP-produced words fault loudly; unmeasured cold words are
            // answered and checked against a contrast run.
            return self.sp_scratchpad.read(idx);
        }
        match PiBusTarget::decode(phys) {
            Some(PiBusTarget::CartRom(offset)) => {
                return self.read_cartridge_word(offset.0, low);
            }
            Some(PiBusTarget::Dom2Save(offset)) => {
                return self
                    .with_dom2(|dom2, now| Ok(dom2.read_word(now, offset.0)))
                    .ok();
            }
            Some(PiBusTarget::Dom1Addr3(_)) => {
                // Absent PI_DOM1_ADDR3 (IS-Viewer / devkit): AD16 open-bus
                // repeated-halfword programmed read.
                return Some(pi_open_bus_word(low));
            }
            None => {}
        }
        if (0x1fc0_07c0..0x1fc0_0800).contains(&phys) {
            let idx = ((phys - 0x1fc0_07c0) >> 2) as usize;
            return Some(u32::from_be_bytes(self.pif_ram.as_chunks::<4>().0[idx]));
        }
        if (0x0500_0000..0x0600_0000).contains(&phys) {
            // Absent N64DD ASIC (PI_DOM2_ADDR1): AD16 open-bus leaves bits 23:16 nonzero.
            return Some(pi_open_bus_word(low));
        }
        if (0x0600_0000..0x0800_0000).contains(&phys) {
            // Absent N64DD IPL ROM (PI_DOM1_ADDR1): zero version nibbles.
            return Some(0);
        }
        match phys {
            // RDRAM config registers (0x03f0_0000..=0x03f0_0024)
            0x03f0_0000..=0x03f0_0024 => Some(0),
            // SP DMA address, status, idle DMA full/busy, semaphore, and PC.
            // SP_RD_LEN/SP_WR_LEN readback is unmodeled and faults.
            0x0404_0000 | 0x0404_0004 | 0x0404_0010
                if self.rsp_launch_policy.is_stop_at_first_launch() =>
            {
                (phys == 0x0404_0010).then_some(0x0000_0001)
            }
            0x0404_0000 => Some(match self.sp_regs.readback_mem_addr() {
                Some(addr) => addr,
                None => {
                    self.modeled_sp_readback_read = true;
                    self.modeled_sp_mem_fill
                }
            }),
            0x0404_0004 => Some(match self.sp_regs.readback_dram_addr() {
                Some(addr) => addr,
                None => {
                    self.modeled_sp_readback_read = true;
                    self.modeled_sp_dram_fill
                }
            }),
            0x0404_0010 => Some(self.sp_regs.status()),
            0x0404_0014 | 0x0404_0018 | 0x0404_001c => Some(0),
            0x0408_0000 => Some(self.sp_pc),
            // Under CompleteModeledTasks, DPC_START/END/CURRENT read hardware
            // reset 0 before any modeled graphics task runs (CPU writes to
            // DPC_START/END still end capture). Once a modeled graphics task
            // has run, real microcode would have written them, so reads are
            // answered with `modeled_dpc_fill` and checked for bank
            // independence via `require_fill_independence`. Under
            // StopAtFirstLaunch they remain unmodeled faults.
            0x0410_0000..=0x0410_0008
                if !self.rsp_launch_policy.is_stop_at_first_launch() =>
            {
                if self.sp_regs.modeled_graphics_task_ran() {
                    self.modeled_dpc_read = true;
                    Some(self.modeled_dpc_fill)
                } else {
                    Some(0)
                }
            }
            // DPC_STATUS reports command buffer ready (matching live
            // `fabric_ops.rs`); read-only idle counters (DPC_CLOCK,
            // DPC_BUFBUSY, DPC_PIPEBUSY, DPC_TMEM) remain 0.
            0x0410_000c => Some(DPC_STATUS_CBUF_READY),
            0x0410_0010..=0x0410_001c => Some(0),
            // MI registers
            0x0430_0000 => Some(0),
            0x0430_0004 => Some(0x0202_0102), // MI_VERSION_REG
            0x0430_0008 => Some(self.mi_intr),
            0x0430_000c => Some(self.mi_intr_mask),
            // VI display/timing registers
            0x0440_0000..=0x0440_000c | 0x0440_0014..=0x0440_0034 => Some(0),
            0x0440_0010 => Some(self.vi_current),
            // AI registers (output-only 2-slot audio FIFO; never mutates RDRAM)
            0x0450_0000..=0x0450_0014 => {
                self.advance_ai();
                match phys {
                    0x0450_0000 => Some(self.ai.dram_addr),
                    0x0450_0004 => Some(self.ai.remaining_len(self.now)),
                    0x0450_0008 => Some(self.ai.control),
                    0x0450_000c => Some(self.ai.status()),
                    0x0450_0010 => Some(self.ai.dacrate),
                    0x0450_0014 => Some(self.ai.bitrate),
                    _ => unreachable!(),
                }
            }
            // PI registers (DMA addresses, IO-busy status, & BSD timing; the
            // length registers are not read back)
            0x0460_0000 => Some(self.pi_dram_addr),
            0x0460_0004 => Some(self.pi_cart_addr),
            0x0460_000c => Some(0),
            0x0460_0010 => {
                self.expire_cart_write();
                Some(if self.cart_write.is_some() {
                    PI_STATUS_IO_BUSY
                } else {
                    0
                })
            }
            0x0460_0014 => Some(u32::from(self.pi_domain1.latency)),
            0x0460_0018 => Some(u32::from(self.pi_domain1.pulse_width)),
            0x0460_001c => Some(u32::from(self.pi_domain1.page_size)),
            0x0460_0020 => Some(u32::from(self.pi_domain1.release)),
            0x0460_0024 => Some(u32::from(self.pi_domain2.latency)),
            0x0460_0028 => Some(u32::from(self.pi_domain2.pulse_width)),
            0x0460_002c => Some(u32::from(self.pi_domain2.page_size)),
            0x0460_0030 => Some(u32::from(self.pi_domain2.release)),
            // RI config registers
            0x0470_0000..=0x0470_001c => Some(0),
            // SI registers
            0x0480_0000 => Some(self.si_dram_addr),
            0x0480_0018 => Some(0), // SI_STATUS_REG: idle
            // All other registers (including SP_RD_LEN/SP_WR_LEN, PI_RD_LEN/WR_LEN,
            // and DPC_START/END/CURRENT under StopAtFirstLaunch) fail loudly
            // rather than returning synthetic zeros.
            _ => None,
        }
    }

    fn mmio_write_word(&mut self, vaddr: u64, value: u32) -> bool {
        let Some(low) = canonical_direct_kseg_low(vaddr) else {
            return false;
        };
        let phys = low & 0x1fff_ffff;
        if !is_boot_capture_word_start(phys) {
            return false;
        }
        if let Some(PiBusTarget::Dom2Save(offset)) = PiBusTarget::decode(phys) {
            return self
                .with_dom2(|dom2, now| dom2.write_word(now, offset.0, value))
                .is_ok();
        }
        if PI_ROM_WINDOW.contains(&phys) {
            self.post_cart_write(value);
            return true;
        }
        if (0x0080_0000..0x03f0_0000).contains(&phys)
            || (0x0500_0000..0x0800_0000).contains(&phys)
            || (0x1fd0_0000..=0x1fff_ffff).contains(&phys)
        {
            // Retail hardware discards direct CPU writes to unpopulated RDRAM,
            // absent N64DD windows, and absent IS-Viewer.
            return true;
        }
        if let Some(idx) = sp_memory_word_index(phys) {
            self.sp_scratchpad.write(idx, value);
            return true;
        }
        if (0x1fc0_07c0..0x1fc0_0800).contains(&phys) {
            let idx = ((phys - 0x1fc0_07c0) >> 2) as usize;
            self.pif_ram.as_chunks_mut::<4>().0[idx] = value.to_be_bytes();
            return true;
        }
        match phys {
            // RDRAM & RI config registers (no RDRAM contents mutated)
            0x03f0_0000..=0x03f0_0024 | 0x0470_0000..=0x0470_001c => true,
            // StopAtFirstLaunch: SP_STATUS manages only interrupt bits, and a
            // task launch (clear HALT without set HALT) or any SP DMA register
            // write marks the RSP launch boundary.
            0x0404_0010 if self.rsp_launch_policy.is_stop_at_first_launch() => {
                if (value & 0x03) == 0x01 {
                    self.hit_rsp_or_rdp_launch = true;
                    return false;
                }
                if (value & 0x08) != 0 {
                    self.mi_intr &= !MI_INTR_SP;
                }
                if (value & 0x10) != 0 {
                    self.mi_intr |= MI_INTR_SP;
                }
                true
            }
            0x0404_0000..=0x0404_000c if self.rsp_launch_policy.is_stop_at_first_launch() => {
                self.hit_rsp_or_rdp_launch = true;
                false
            }
            // Modeled policies: SP_STATUS halt/interrupt/signal management; a
            // task launch is completed by the capture-only RSP model or refused.
            0x0404_0010 => match self
                .sp_regs
                .write_status(value, &mut self.sp_scratchpad, self.now)
            {
                Ok(effect) => {
                    self.apply_sp_effect(effect);
                    true
                }
                Err(fault) => {
                    self.rsp_model_fault = Some(fault);
                    false
                }
            },
            0x0404_0000 => {
                self.sp_regs.set_mem_addr(value);
                true
            }
            0x0404_0004 => {
                self.sp_regs.set_dram_addr(value);
                true
            }
            0x0404_0008 | 0x0404_000c => {
                let direction = if phys == 0x0404_0008 {
                    SpDmaDirection::RdramToSp
                } else {
                    SpDmaDirection::SpToRdram
                };
                match self.sp_regs.queue_dma(value, direction) {
                    Ok(()) => true,
                    Err(fault) => {
                        self.rsp_model_fault = Some(fault);
                        false
                    }
                }
            }
            // CPU-driven DPC_START/END marks entry into the live RDP frame loop
            // once non-boot code has already materialized and executed.
            0x0410_0000..=0x0410_0004 => {
                self.hit_rsp_or_rdp_launch = true;
                false
            }
            0x0404_001c => true, // SP_SEMAPHORE_REG clear
            0x0408_0000 => {
                // SP_PC_REG: 12-bit word-aligned RSP PC (bits 11:2), writable while halted.
                self.sp_pc = value & 0x0ffc;
                true
            }
            // DPC_STATUS_REG clear/freeze bits (DPC_START/END handled above).
            0x0410_000c => true,
            // MI_MODE_REG
            0x0430_0000 => {
                if (value & 0x0800) != 0 {
                    self.mi_intr &= !MI_INTR_DP;
                }
                true
            }
            // MI_INTR_MASK_REG
            0x0430_000c => {
                for bit in 0..6u32 {
                    let clear_bit = 1u32 << (bit * 2);
                    let set_bit = 1u32 << (bit * 2 + 1);
                    let mask_bit = 1u32 << bit;
                    if (value & clear_bit) != 0 {
                        self.mi_intr_mask &= !mask_bit;
                    }
                    if (value & set_bit) != 0 {
                        self.mi_intr_mask |= mask_bit;
                    }
                }
                true
            }
            // VI display/timing registers (0x0440_0010 also clears MI_INTR_VI)
            0x0440_0000..=0x0440_000c | 0x0440_0014..=0x0440_0034 => true,
            0x0440_0010 => {
                self.mi_intr &= !MI_INTR_VI;
                true
            }
            // AI registers (output-only 2-slot audio FIFO; AI_STATUS clears MI_INTR_AI)
            0x0450_0000..=0x0450_0014 => {
                self.advance_ai();
                match phys {
                    0x0450_0000 => {
                        if !self.ai.fifo_full() {
                            self.ai.dram_addr = value & AI_DRAM_ADDR_MASK;
                        }
                    }
                    0x0450_0004 => {
                        let len = value & AI_LEN_MASK;
                        if self.ai.enqueue(len, self.now) {
                            self.mi_intr |= MI_INTR_AI;
                        }
                    }
                    0x0450_0008 => {
                        self.ai.write_control(value, self.now);
                    }
                    0x0450_000c => {
                        self.mi_intr &= !MI_INTR_AI;
                    }
                    0x0450_0010 => {
                        self.ai.write_dacrate(value & AI_DACRATE_MASK, self.now);
                    }
                    0x0450_0014 => {
                        self.ai.bitrate = value & AI_BITRATE_MASK;
                    }
                    _ => unreachable!(),
                }
                true
            }
            // PI DMA & BSD timing
            0x0460_0000 => {
                self.pi_dram_addr = value & 0x00ff_fffe;
                true
            }
            0x0460_0004 => {
                self.pi_cart_addr = value & 0xffff_fffe;
                true
            }
            0x0460_0008 | 0x0460_000c => {
                let direction = if phys == 0x0460_000c {
                    DmaDirection::ToRdram
                } else {
                    DmaDirection::FromRdram
                };
                // Only save storage takes an RDRAM-to-device transfer here.
                if direction == DmaDirection::FromRdram
                    && !matches!(
                        PiBusTarget::decode(self.pi_cart_addr),
                        Some(PiBusTarget::Dom2Save(_))
                    )
                {
                    return false;
                }
                self.pending_pi_dma = Some(PendingPiDma {
                    dram_phys: self.pi_dram_addr,
                    cart_addr: self.pi_cart_addr,
                    len: (value & 0x00ff_ffff) + 1,
                    direction,
                });
                true
            }
            0x0460_0010 => {
                if (value & 0x01) != 0 {
                    self.cart_write = None;
                }
                if (value & 0x02) != 0 {
                    self.mi_intr &= !MI_INTR_PI;
                }
                true
            }
            0x0460_0014 => {
                self.pi_domain1.latency = value as u8;
                true
            }
            0x0460_0018 => {
                self.pi_domain1.pulse_width = value as u8;
                true
            }
            0x0460_001c => {
                self.pi_domain1.page_size = (value & 0x0f) as u8;
                true
            }
            0x0460_0020 => {
                self.pi_domain1.release = (value & 0x03) as u8;
                true
            }
            0x0460_0024 => {
                self.pi_domain2.latency = value as u8;
                true
            }
            0x0460_0028 => {
                self.pi_domain2.pulse_width = value as u8;
                true
            }
            0x0460_002c => {
                self.pi_domain2.page_size = (value & 0x0f) as u8;
                true
            }
            0x0460_0030 => {
                self.pi_domain2.release = (value & 0x03) as u8;
                true
            }
            // SI registers
            0x0480_0000 => {
                self.si_dram_addr = value & 0x00ff_fff8;
                true
            }
            0x0480_0004 => {
                self.pending_si_dma = Some(PendingSiDma {
                    dram_phys: self.si_dram_addr,
                    to_rdram: true,
                });
                true
            }
            0x0480_0010 => {
                self.pending_si_dma = Some(PendingSiDma {
                    dram_phys: self.si_dram_addr,
                    to_rdram: false,
                });
                true
            }
            0x0480_0018 => {
                self.mi_intr &= !MI_INTR_SI;
                true
            }
            // Unsupported MMIO writes (unmodeled registers) fault loudly.
            _ => false,
        }
    }
}

thread_local! {
    static ACTIVE_BOOT_CAPTURE: RefCell<Option<CaptureThreadState>> = const { RefCell::new(None) };
}

fn boot_capture_write_observer(event: GuestWriteEvent) {
    let (physical_offset, len) = event.range();
    ACTIVE_BOOT_CAPTURE.with(|slot| {
        if let Some(state) = slot.borrow_mut().as_mut() {
            state.record_write(physical_offset, len);
        }
    });
}

fn boot_capture_mmio_read(vaddr: u64) -> Option<u32> {
    ACTIVE_BOOT_CAPTURE.with(|slot| {
        slot.borrow_mut()
            .as_mut()
            .and_then(|state| state.mmio_read_word(vaddr))
    })
}

fn boot_capture_mmio_write(vaddr: u64, value: u32) -> bool {
    ACTIVE_BOOT_CAPTURE.with(|slot| {
        slot.borrow_mut()
            .as_mut()
            .is_some_and(|state| state.mmio_write_word(vaddr, value))
    })
}

struct CaptureHooksGuard;

impl CaptureHooksGuard {
    fn install(initial: CaptureThreadState) -> Self {
        ACTIVE_BOOT_CAPTURE.with(|slot| {
            assert!(
                slot.borrow().is_none(),
                "nested deterministic boot capture on same thread"
            );
            *slot.borrow_mut() = Some(initial);
        });
        set_write_observer(Some(boot_capture_write_observer));
        set_mmio_hooks(Some(boot_capture_mmio_read), Some(boot_capture_mmio_write));
        Self
    }
}

impl Drop for CaptureHooksGuard {
    fn drop(&mut self) {
        set_write_observer(None);
        set_mmio_hooks(None, None);
        ACTIVE_BOOT_CAPTURE.with(|slot| {
            *slot.borrow_mut() = None;
        });
    }
}

struct BootCaptureMmioPort;

impl MmioPort for BootCaptureMmioPort {
    fn read_w(&mut self, vaddr: u64) -> MmioOutcome<u32> {
        if !is_boot_capture_mmio_addr(vaddr) {
            return MmioOutcome::NotMmio;
        }
        match boot_capture_mmio_read(vaddr) {
            Some(word) => MmioOutcome::Handled(word),
            None => MmioOutcome::Fault { addr: vaddr },
        }
    }

    fn write_w(&mut self, vaddr: u64, value: u32) -> MmioOutcome<()> {
        let is_cart_rom = canonical_direct_kseg_low(vaddr).is_some_and(|low| {
            let phys = low & 0x1fff_ffff;
            (0x1000_0000..0x1fc0_0000).contains(&phys)
        });
        if !is_boot_capture_mmio_addr(vaddr) && !is_cart_rom {
            return MmioOutcome::NotMmio;
        }
        if boot_capture_mmio_write(vaddr, value) {
            MmioOutcome::Handled(())
        } else {
            MmioOutcome::Fault { addr: vaddr }
        }
    }
}

struct BootCaptureCartridgePort;

impl CartridgeWordPort for BootCaptureCartridgePort {
    fn read_w(&mut self, address: AlignedDirectWordAddress) -> CartridgeReadOutcome {
        let low = address.get() as u32;
        if !((0x9000_0000..0x9fc0_0000).contains(&low) || (0xb000_0000..0xbfc0_0000).contains(&low))
        {
            return CartridgeReadOutcome::NotCartridge;
        }
        let rom_offset = (low & 0x1fff_ffff) - 0x1000_0000;
        ACTIVE_BOOT_CAPTURE.with(|slot| {
            match slot
                .borrow_mut()
                .as_mut()
                .and_then(|state| state.read_cartridge_word(rom_offset, low))
            {
                Some(word) => CartridgeReadOutcome::Handled(word),
                None => CartridgeReadOutcome::Fault,
            }
        })
    }

    fn classify_store_w(&mut self, address: AlignedDirectWordAddress) -> CartridgeStoreOutcome {
        // `BootCaptureMmioPort::write_w` intercepts and discards direct CPU
        // writes to cartridge ROM before this port is consulted (matching
        // retail hardware). Retain `ReadOnlyFault` here as a fail-closed
        // backstop for any caller bypassing the MMIO port.
        let low = address.get() as u32;
        if (0x9000_0000..0x9fc0_0000).contains(&low) || (0xb000_0000..0xbfc0_0000).contains(&low) {
            CartridgeStoreOutcome::ReadOnlyFault
        } else {
            CartridgeStoreOutcome::NotCartridge
        }
    }
}

#[derive(Clone)]
struct TranslationSnapshot {
    cop0_status: u32,
    cop0_entry_hi: u64,
    tlb_entries: [TlbEntryRaw; 32],
}

impl TranslationSnapshot {
    fn capture(ctx: &RecompContext) -> Self {
        Self {
            cop0_status: ctx.cop0_status,
            cop0_entry_hi: ctx.cop0_entry_hi,
            tlb_entries: *ctx.tlb_entries,
        }
    }

    fn to_recomp_context(&self) -> RecompContext {
        let mut ctx = RecompContext::default();
        ctx.cop0_status = self.cop0_status;
        ctx.cop0_entry_hi = self.cop0_entry_hi;
        ctx.tlb_entries.replace(self.tlb_entries);
        ctx
    }
}

struct ExecutedObservation {
    virtual_pc: u32,
    translation: TranslationSnapshot,
    /// The last instruction boundary at which the word ran.
    last_run: u32,
}

/// Execute one fresh, isolated deterministic boot-capture run under
/// `instruction_budget`, plus the contrast run it needs if it read state no
/// allowed source establishes.
pub fn execute_boot_capture_run(
    rom: &NormalizedRom,
    config: BootCaptureConfigV1,
) -> Result<BootCaptureRunSnapshotV1, BootCaptureError> {
    let mut run = execute_on_fresh_thread(rom, config, RunFills::CANONICAL)?;
    require_fill_independence(rom, config, &mut run)?;
    Ok(run.snapshot)
}

fn execute_on_fresh_thread(
    rom: &NormalizedRom,
    config: BootCaptureConfigV1,
    fills: RunFills,
) -> Result<IsolatedRun, BootCaptureError> {
    let [run] = capture_workers(rom, config, [fills]);
    worker_result(run)
}

fn capture_workers<const N: usize>(
    rom: &NormalizedRom,
    config: BootCaptureConfigV1,
    fills: [RunFills; N],
) -> [std::thread::Result<Result<IsolatedRun, BootCaptureError>>; N] {
    run_scoped(fills, |fill| {
        if config.instruction_budget == 0 {
            return Err(BootCaptureError::InvalidInstructionBudget {
                instruction_budget: 0,
                retired_instructions: 0,
            });
        }
        let ipl3 = Ipl3Build::identify(&rom.bytes);
        let geometry = resolve_initial_boot_geometry(rom)?;
        execute_boot_capture_run_isolated(rom, config, ipl3, fill, geometry)
    })
}

// Join every worker before inspecting either result. A faster second error
// or panic must never displace the first run's refusal.
fn run_scoped<T: Send, const N: usize>(
    fills: [RunFills; N],
    run: impl Fn(RunFills) -> T + Sync,
) -> [std::thread::Result<T>; N] {
    const { assert!(N == 1 || N == 2) };
    std::thread::scope(|scope| {
        let run = &run;
        let workers = fills.map(|fill| scope.spawn(move || run(fill)));
        workers.map(|worker| worker.join())
    })
}

fn worker_result<T>(result: std::thread::Result<T>) -> T {
    result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BootCopyGeometry {
    va_start: u32,
    phys_start: u32,
    copy_len: u32,
}

fn resolve_initial_boot_geometry(
    rom: &NormalizedRom,
) -> Result<BootCopyGeometry, BootCaptureError> {
    let mut probe_facts = FactDb::new();
    let discovery = discover_boot_bank(rom, &mut probe_facts);
    boot_geometry_from_probe(rom, discovery, &probe_facts)
}

fn boot_geometry_from_probe(
    rom: &NormalizedRom,
    discovery: BootBankDiscovery,
    probe_facts: &FactDb,
) -> Result<BootCopyGeometry, BootCaptureError> {
    if rom.len() <= BOOT_COPY_ROM_START as usize {
        return Err(BootCaptureError::InvalidBootGeometry {
            reason: format!(
                "ROM length 0x{:x} does not extend past 0x{:x} header/IPL3 prefix",
                rom.len(),
                BOOT_COPY_ROM_START
            ),
        });
    }
    let (boot_va_start, boot_copy_len) = match discovery {
        BootBankDiscovery::Proven { .. } => probe_facts
            .proven_rom_mappings()
            .into_iter()
            .find_map(|fact| match fact {
                Fact::RomMapping {
                    bank,
                    rom_space: RomAddressSpace::Physical,
                    rom_start,
                    rom_end,
                    va_start,
                    ..
                } if bank == BOOT_BANK
                    && *rom_start == BOOT_COPY_ROM_START
                    && *rom_end as usize <= rom.len() =>
                {
                    Some((*va_start, rom_end.checked_sub(*rom_start)?))
                }
                _ => None,
            })
            .ok_or_else(|| BootCaptureError::InvalidBootGeometry {
                reason: "proven boot bank lacks a bounded physical ROM mapping".to_owned(),
            })?,
        BootBankDiscovery::Open { .. } => {
            let available = (rom.len() - BOOT_COPY_ROM_START as usize).min(BOOT_COPY_SIZE as usize);
            let copy_len = (available as u32) & !3;
            let va_start = Ipl3Build::identify(&rom.bytes)
                .checked_effective_boot_entry(rom.header.entry_point)
                .unwrap_or(rom.header.entry_point);
            (va_start, copy_len)
        }
    };
    if boot_copy_len == 0 || !boot_va_start.is_multiple_of(4) {
        return Err(BootCaptureError::InvalidBootGeometry {
            reason: format!(
                "invalid initial boot VA 0x{boot_va_start:08x} or copy length 0x{boot_copy_len:x}"
            ),
        });
    }
    if !(0x8000_0000..0xc000_0000).contains(&boot_va_start) {
        return Err(BootCaptureError::InvalidBootGeometry {
            reason: format!(
                "boot entry VA 0x{boot_va_start:08x} lies outside direct KSEG0/KSEG1 RDRAM"
            ),
        });
    }
    let boot_phys_start = boot_va_start & 0x1fff_ffff;
    let boot_phys_end = boot_phys_start.checked_add(boot_copy_len).ok_or_else(|| {
        BootCaptureError::InvalidBootGeometry {
            reason: "boot physical range overflow".to_owned(),
        }
    })?;
    if boot_phys_end > MAX_BOOT_CAPTURE_RDRAM_BYTES {
        return Err(BootCaptureError::InvalidBootGeometry {
            reason: format!(
                "boot physical range [0x{boot_phys_start:08x}, 0x{boot_phys_end:08x}) exceeds 8 MiB RDRAM"
            ),
        });
    }
    if boot_va_start.checked_add(boot_copy_len).is_none() {
        return Err(BootCaptureError::InvalidBootGeometry {
            reason: "boot virtual range overflow".to_owned(),
        });
    }
    Ok(BootCopyGeometry {
        va_start: boot_va_start,
        phys_start: boot_phys_start,
        copy_len: boot_copy_len,
    })
}

/// Install the words the boot harness installs, from the runtime's own table,
/// so a capture sees the same osTvType, osCicId, and CIC-6105 RDRAM-size word.
fn seed_ipl_boot_globals(mem: &mut Rdram<'_>, tv_type: TvType, ipl3: Ipl3Build) {
    for (address, value) in IplBootGlobals::cold(tv_type, ipl3).words() {
        mem.store_w(0xffff_ffff_8000_0000 | u64::from(address.offset()), value);
    }
}

fn execute_boot_capture_run_isolated(
    rom: &NormalizedRom,
    config: BootCaptureConfigV1,
    ipl3: Ipl3Build,
    fills: RunFills,
    geometry: BootCopyGeometry,
) -> Result<IsolatedRun, BootCaptureError> {
    let instruction_budget = config.instruction_budget;
    let vi_cadence = config.vi_cadence;
    let instructions_per_vi_field = vi_cadence.instructions_per_vi_field();
    let BootCopyGeometry {
        va_start: boot_va_start,
        phys_start: boot_phys_start,
        copy_len: boot_copy_len,
    } = geometry;
    let boot_va_end = boot_va_start + boot_copy_len;
    let boot_phys_end = boot_phys_start + boot_copy_len;

    let mut rdram_backing = vec![0u8; RDRAM_LEN];
    let mut mem = Rdram::new(&mut rdram_backing);

    // Seed the IPL-owned low-memory globals and the initial IPL3 boot copy
    // BEFORE installing write observers so only guest-produced mutations are
    // tracked.
    let tv_type = resolve_rom_tv_type(&rom.bytes);
    seed_ipl_boot_globals(&mut mem, tv_type, ipl3);

    let rom_boot_start = BOOT_COPY_ROM_START as usize;
    let rom_boot_end = rom_boot_start + boot_copy_len as usize;
    for (word_idx, chunk) in rom.bytes[rom_boot_start..rom_boot_end]
        .chunks_exact(4)
        .enumerate()
    {
        let word = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let vaddr = 0xffff_ffff_8000_0000 | u64::from(boot_phys_start + (word_idx as u32) * 4);
        mem.store_w(vaddr, word);
    }

    if let Some(writeback) = fn64_abi::Ipl3RspWriteback::from_rom(&rom.bytes) {
        if writeback.overlapping_row(boot_phys_start..boot_phys_end).is_some() {
            return Err(BootCaptureError::InvalidBootGeometry {
                reason: "boot bank overlaps IPL3 RSP writeback".into(),
            });
        }
        writeback.install(&mut rdram_backing);
    }
    let mut mem = Rdram::new(&mut rdram_backing);
    let boot_va_span = VirtualSpan::try_new(boot_va_start, boot_va_end)
        .expect("validated boot VA span");
    let boot_phys_span = PhysicalSpan::try_new(boot_phys_start, boot_phys_end)
        .expect("validated boot physical span");

    let pi_domain1 = initial_pi_domain1_timing(&rom.bytes);
    let mut pi_buffer = [0; 128];
    let _hooks = CaptureHooksGuard::install(CaptureThreadState {
        rom_bytes: rom.bytes.clone(),
        guest_written: WordBitmap::new(),
        written_low_mem_words: [false; (LOW_MEM_EXCEPTION_PAGE_END / 4) as usize],
        unit_written_words: Vec::new(),
        pi_dram_addr: 0,
        pi_cart_addr: 0,
        pi_domain1,
        pi_domain2: PiDomainTiming::default(),
        cart_write: None,
        pending_pi_dma: None,
        si_dram_addr: 0,
        pending_si_dma: None,
        ai: CaptureAiState::new(config.vi_cadence),
        mi_intr: 0,
        mi_intr_mask: 0,
        vi_current: 0,
        sp_pc: 0,
        rsp_launch_policy: config.rsp_launch_policy,
        sp_regs: SpRegisterFile::for_capture(config),
        sp_scratchpad: SpScratchpad::for_boot(fn64_abi::post_ipl3_sp_banks(ipl3), fills.cold_sp),
        rsp_model_fault: None,
        pif_ram: [0; 64],
        hit_rsp_or_rdp_launch: false,
        boot_va_start,
        boot_copy_len,
        device_profile: None,
        dom2: None,
        save_fill: fills.save,
        dom2_fault: None,
        modeled_dpc_fill: fills.modeled_dpc,
        modeled_dpc_read: false,
        modeled_sp_mem_fill: fills.modeled_sp_mem,
        modeled_sp_dram_fill: fills.modeled_sp_dram,
        modeled_sp_readback_read: false,
        now: 0,
    });

    let mut ctx = RecompContext::new();
    ctx.initialize_invalid_tlb_entries();
    ctx.cop0_status = BOOT_CAPTURE_INITIAL_COP0_STATUS;
    ctx.set_r(29, BOOT_CAPTURE_INITIAL_SP);
    ctx.set_r32(31, BOOT_CAPTURE_SENTINEL_RETURN_PC as i32);
    ctx.set_thread_return_pc(Some(BOOT_CAPTURE_SENTINEL_RETURN_PC));

    let mut catalog = DynamicMappedUnitCatalogV1::new_linked();
    let mut mmio_port = BootCaptureMmioPort;
    let mut cartridge_port = BootCaptureCartridgePort;

    let mut pif_latch = fn64_runtime::device::PifDmaLatch::default();
    let mut pif = None;
    let mut pc = boot_va_start;
    let mut retired_instructions = 0u32;
    let mut cop0_count_phase = 0u8;
    let mut prev_in_boot = true;
    let mut prev_was_in_boot_shadow = false;
    let mut prev_delta: Option<i64> = None;
    let mut last_was_call = false;

    let boot_rom_slice = &rom.bytes[rom_boot_start..rom_boot_end];
    let mut boot_executed = WordBitmap::new();
    let mut guest_executed = WordBitmap::new();
    let mut unobservable_jump_chain_fetch = false;
    let mut boot_executed_max_pa: Option<u32> = None;
    let mut executed_by_pa: BTreeMap<u32, ExecutedObservation> = BTreeMap::new();
    let mut observed_roots = ObservedRoots::default();
    let mut ledger = GenerationLedger::new(mem.as_mut_slice());
    let mut vector_saves: Vec<_> = vector_save_slots(boot_rom_slice, boot_va_start)
        .into_iter()
        .map(VectorSave::new)
        .collect();
    let mut previous_pc = None;
    let mut straight = 0u32;
    let mut observed_boot_roots: BTreeSet<u32> = BTreeSet::from([boot_va_start]);
    let mut pending_rsp_launch_fault: Option<(u32, String)> = None;

    const CAUSE_IP2: u32 = 1 << 10;
    const CAUSE_IP7: u32 = 1 << 15;
    const STATUS_IE: u32 = 1 << 0;
    const STATUS_EXL: u32 = 1 << 1;
    const STATUS_ERL: u32 = 1 << 2;

    let vector_installed = |vec_pc: u32| -> bool {
        if !(0x8000_0000..0x8000_0400).contains(&vec_pc) || !vec_pc.is_multiple_of(4) {
            return false;
        }
        let word_idx = ((vec_pc - 0x8000_0000) >> 2) as usize;
        ACTIVE_BOOT_CAPTURE.with(|slot| {
            slot.borrow()
                .as_ref()
                .is_some_and(|state| state.written_low_mem_words[word_idx])
        })
    };

    let advance_deterministic_clocks =
        |ctx: &mut RecompContext,
         retired: &mut u32,
         phase: &mut u8,
         step_instructions: u32,
         count_written: bool| {
            // Capture uses retired instructions for Count, VI and its budget.
            // An interior Count read includes the open unit's stalls, so none
            // may leak into the next unit, even across an MTC0 Count.
            fn64_cpu_runtime::take_mmio_stall_cycles();
            let prev_retired = *retired;
            *retired = prev_retired.saturating_add(step_instructions);
            // Match `fn64-abi/src/recompiled/runners.rs` (`set_cp0_count` then
            // `InstructionCheckpoint` advance): commit an MTC0 Count write
            // (resetting half-rate phase to 0) BEFORE charging the unit's
            // retired instructions.
            if count_written {
                *phase = 0;
            }
            let prev_count = ctx.cop0_count;
            let total = u32::from(*phase).saturating_add(step_instructions);
            let count_delta = total / 2;
            *phase = (total & 1) as u8;
            let next_count = prev_count.wrapping_add(count_delta);
            ctx.synchronize_cop0_timing(next_count, *phase, ctx.cop0_compare);
            if count_delta > 0
                && ctx.cop0_compare.wrapping_sub(prev_count.wrapping_add(1)) < count_delta
            {
                ctx.cop0_cause |= CAUSE_IP7;
            }
            let vi_line = vi_cadence.vi_current_line(*retired);
            let vi_field_crossed = (prev_retired / instructions_per_vi_field)
                != (*retired / instructions_per_vi_field);
            ACTIVE_BOOT_CAPTURE.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    state.vi_current = vi_line;
                    state.now = u64::from(*retired);
                    let effect = state.sp_regs.advance(state.now, &mut state.sp_scratchpad);
                    state.apply_sp_effect(effect);
                    state.expire_cart_write();
                    state.advance_ai();
                    if vi_field_crossed {
                        state.mi_intr |= MI_INTR_VI;
                    }
                }
            });
        };

    let mut boundary = 0u32;
    while retired_instructions < instruction_budget {
        boundary = boundary
            .checked_add(1)
            .expect("boot capture instruction boundaries fit u32");
        // Reflect active masked RCP interrupts onto COP0 Cause.IP2; deliver a
        // VR4300 Interrupt exception to 0x8000_0180 when enabled and installed.
        let rcp_irq_pending = ACTIVE_BOOT_CAPTURE.with(|slot| {
            slot.borrow()
                .as_ref()
                .is_some_and(|state| (state.mi_intr & state.mi_intr_mask) != 0)
        });
        if rcp_irq_pending {
            ctx.cop0_cause |= CAUSE_IP2;
        } else {
            ctx.cop0_cause &= !CAUSE_IP2;
        }
        let pending_masked_ip = ctx.cop0_cause & ctx.cop0_status & 0x0000_ff00;
        if pending_masked_ip != 0
            && (ctx.cop0_status & (STATUS_IE | STATUS_EXL | STATUS_ERL)) == STATUS_IE
            && vector_installed(0x8000_0180)
        {
            ctx.cop0_epc = pc as i32 as i64 as u64;
            ctx.cop0_cause &= !((1u32 << 31) | (0x1fu32 << 2));
            ctx.cop0_status |= STATUS_EXL;
            last_was_call = false;
            pc = 0x8000_0180;
        }

        ACTIVE_BOOT_CAPTURE.with(|slot| {
            if let Some(state) = slot.borrow_mut().as_mut() {
                state.unit_written_words.clear();
                state.hit_rsp_or_rdp_launch = false;
                state.rsp_model_fault = None;
                state.dom2_fault = None;
            }
        });

        let pre_exec_translation = TranslationSnapshot::capture(&ctx);
        let remaining = instruction_budget - retired_instructions;
        let step_budget = InstructionBudget::new(remaining.min(2)).expect("nonzero step budget");
        let fast_run = {
            let mut port = fn64_cpu_runtime::MemoryPort::new(&mut mmio_port, &mut cartridge_port);
            match catalog.activate_and_run_fast_with_memory_port(
                ExecutionKey::new(RuntimeBankId::new(0), GuestPc::new(pc)),
                step_budget,
                &mut ctx,
                &mut mem,
                &mut port,
                |_| false,
            ) {
                Ok(run) => run,
                Err(DynamicMappedErrorV1::Fetch {
                    fault,
                    attempted_instructions,
                }) => {
                    let mut probe_ctx = ctx.clone();
                    if let Some(vector) = fault.enter_exception(&mut probe_ctx) {
                        let vec_pc = vector.get();
                        if vector_installed(vec_pc) {
                            ctx = probe_ctx;
                            let step = attempted_instructions.max(1).min(remaining);
                            advance_deterministic_clocks(
                                &mut ctx,
                                &mut retired_instructions,
                                &mut cop0_count_phase,
                                step,
                                false,
                            );
                            last_was_call = false;
                            pc = vec_pc;
                            continue;
                        }
                    }
                    return Err(BootCaptureError::ExecutionFault {
                        pc,
                        detail: format!(
                            "{fault} after {attempted_instructions} attempted instruction fetch(es)"
                        ),
                    });
                }
                Err(error) => {
                    return Err(BootCaptureError::ExecutionFault {
                        pc,
                        detail: error.to_string(),
                    });
                }
            }
        };

        if fast_run.run.instructions == 0 && matches!(fast_run.run.exit, BlockExit::Checkpoint(_)) {
            // Remaining 1-instruction budget could not fit a 2-word branch+delay unit.
            break;
        }

        let fetched = fast_run.instruction_slice();
        if (fetched.len() == 2
            && RdramPhysAddr::from_word_aligned(fetched[1].physical_address)
                .is_none_or(|pa| decode(ledger.settled_word(pa.get())).has_delay_slot()))
            || fast_run.run.instructions as usize > fetched.len()
        {
            // A branch/jump inside a delay slot enters `semantic::jump_chain`,
            // which may fetch target instructions outside the 2-word `fetched`
            // slice. Fail closed on guarded-unmapped-exit observation.
            unobservable_jump_chain_fetch = true;
        }
        let primary_pa = fetched[0].physical_address;

        // Reconcile every executed instruction word against:
        // 1. Writes committed during this very unit (catches first-entry self-overwrites).
        // 2. Materialized backing: guest-written RDRAM (including overlays written over
        //    unexecuted trailing data/BSS inside `boot_va_span`) or IPL3 boot physical
        //    RDRAM accessed via a non-boot VA (e.g. a runtime-installed KUSEG/KSEG2 alias).
        let mut boot_unit_words = Vec::with_capacity(2);
        let mut captured_words = Vec::with_capacity(2);
        let mut slot0_in_boot = true;
        let mut slot0_was_captured = false;
        for (slot_idx, fetched_word) in fetched.iter().enumerate() {
            let word_pc = pc.wrapping_add((slot_idx as u32) * 4);
            let Some(word_pa) = RdramPhysAddr::from_word_aligned(fetched_word.physical_address)
            else {
                return Err(BootCaptureError::ExecutedUnwrittenRdram {
                    pc: word_pc,
                    physical_address: fetched_word.physical_address,
                });
            };
            let live_word = ledger.settled_word(word_pa.get());
            let continue_in_boot_shadow =
                (slot_idx > 0 && slot0_was_captured) || (slot_idx == 0 && prev_was_in_boot_shadow);
            let (self_overwritten, mutated_executed_boot_word, region) =
                ACTIVE_BOOT_CAPTURE.with(|slot| {
                    let borrow = slot.borrow();
                    let state = borrow.as_ref().expect("active boot-capture state");
                    let backing_view = BootBackingView {
                        boot_va: boot_va_span,
                        boot_phys: boot_phys_span,
                        boot_rom_bytes: boot_rom_slice,
                        guest_written: &state.guest_written,
                        boot_executed: &boot_executed,
                        boot_executed_max_pa,
                    };
                    let next_word_is_override = slot_idx == 0
                        && boot_va_span.contains(word_pc)
                        && boot_phys_span.contains(word_pa)
                        && !boot_executed.get(word_pa.word_index())
                        && state.guest_written.get(word_pa.word_index())
                        && word_pa
                            .get()
                            .checked_add(4)
                            .and_then(RdramPhysAddr::from_word_aligned)
                            .is_some_and(|next_pa| {
                                boot_phys_span.contains(next_pa)
                                    && !boot_executed.get(next_pa.word_index())
                                    && state.guest_written.get(next_pa.word_index())
                                    && backing_view.cold_boot_word(next_pa).is_some_and(|cold| {
                                        cold != ledger.settled_word(next_pa.get())
                                    })
                            });
                    let mutated_executed_boot_word = boot_executed.get(word_pa.word_index())
                        && backing_view
                            .cold_boot_word(word_pa)
                            .is_some_and(|cold| cold != live_word);
                    (
                        state.unit_written_words.contains(&word_pa.get()),
                        mutated_executed_boot_word,
                        backing_view.classify_fetch(
                            word_pc,
                            word_pa,
                            live_word,
                            continue_in_boot_shadow,
                            next_word_is_override,
                        ),
                    )
                });
            if slot_idx == 0 {
                slot0_in_boot = matches!(
                    region,
                    FetchRegion::LowMemExceptionPage | FetchRegion::DirectBootBank
                );
                slot0_was_captured = matches!(region, FetchRegion::CapturedCandidate { .. });
            }
            guest_executed.set(word_pa.word_index());
            match region {
                FetchRegion::LowMemExceptionPage => continue,
                FetchRegion::DirectBootBank => {
                    if mutated_executed_boot_word {
                        return Err(BootCaptureError::CapturedCodeOverwrittenDuringBoot {
                            physical_address: word_pa.get(),
                        });
                    }
                    boot_executed.set(word_pa.word_index());
                    boot_executed_max_pa = Some(
                        boot_executed_max_pa.map_or(word_pa.get(), |max| max.max(word_pa.get())),
                    );
                    boot_unit_words.push(word_pa.get());
                    if self_overwritten && ledger.word_changed(word_pa.get(), mem.as_mut_slice()) {
                        return Err(BootCaptureError::CapturedCodeOverwrittenDuringBoot {
                            physical_address: word_pa.get(),
                        });
                    }
                    continue;
                }
                FetchRegion::CapturedCandidate { backing } => {
                    if self_overwritten && ledger.word_changed(word_pa.get(), mem.as_mut_slice()) {
                        return Err(BootCaptureError::CapturedCodeOverwrittenDuringBoot {
                            physical_address: word_pa.get(),
                        });
                    }
                    if matches!(backing, CapturedWordBacking::Unwritten) {
                        return Err(BootCaptureError::ExecutedUnwrittenRdram {
                            pc: word_pc,
                            physical_address: word_pa.get(),
                        });
                    }
                    record_executed_word(
                        word_pc,
                        word_pa.get(),
                        &pre_exec_translation,
                        boundary,
                        &mut executed_by_pa,
                    )?;
                    captured_words.push(word_pa.get());
                }
            }
        }

        let in_boot = slot0_in_boot;
        if !in_boot {
            let current_delta = i64::from(pc) - i64::from(primary_pa);
            if prev_in_boot || last_was_call || prev_delta != Some(current_delta) {
                observed_roots.insert(pc, primary_pa);
            }
            prev_delta = Some(current_delta);
        } else {
            if boot_va_span.contains(pc) && (!prev_in_boot || last_was_call) {
                observed_boot_roots.insert(pc);
            }
            prev_delta = None;
        }
        prev_was_in_boot_shadow = !in_boot && boot_va_span.contains(pc);
        prev_in_boot = in_boot;

        // Commit any synchronous PI DMA or SI DMA queued by an MMIO store in this unit.
        let (pending_dma, pending_si) = ACTIVE_BOOT_CAPTURE.with(|slot| {
            let mut b = slot.borrow_mut();
            let state = b.as_mut().expect("active boot-capture state");
            (state.pending_pi_dma.take(), state.pending_si_dma.take())
        });
        if let Some(dma) = pending_dma {
            let next = apply_synchronous_pi_dma(&rom.bytes, &mut mem, &mut pi_buffer, dma)?;
            ACTIVE_BOOT_CAPTURE.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    state.pi_dram_addr = next.dram;
                    state.pi_cart_addr = next.cart;
                    state.mi_intr |= MI_INTR_PI;
                }
            });
        }
        let pending_sp = ACTIVE_BOOT_CAPTURE.with(|slot| {
            slot.borrow_mut()
                .as_mut()
                .and_then(|state| state.sp_regs.take_pending_dma())
        });
        if let Some(sp_dma) = pending_sp {
            apply_synchronous_sp_dma(&mut mem, sp_dma)
                .map_err(|fault| BootCaptureError::RspTaskModelRefused {
                    pc,
                    detail: fault.to_string(),
                })?;
            ACTIVE_BOOT_CAPTURE.with(|slot| {
                if let Some(state) = slot.borrow_mut().as_mut() {
                    state.sp_regs.complete_dma(sp_dma);
                }
            });
        }
        if let Some(si) = pending_si {
            if si.dram_phys.saturating_add(64) > MAX_BOOT_CAPTURE_RDRAM_BYTES {
                return Err(BootCaptureError::ExecutionFault {
                    pc,
                    detail: format!(
                        "boot capture SI DMA [dram=0x{:08x}, len=0x40) exceeds 8 MiB RDRAM",
                        si.dram_phys
                    ),
                });
            }
            let now = fn64_runtime::Cycles::new(u64::from(retired_instructions));
            let mut ram = ACTIVE_BOOT_CAPTURE
                .with(|slot| slot.borrow().as_ref().expect("active state").pif_ram);
            let base = 0xffff_ffff_8000_0000 | u64::from(si.dram_phys);
            if si.to_rdram {
                if pif_latch.runs_pif(fn64_runtime::SiDmaKind::PifToDram, &ram) {
                    // Defer the flash probe until a read actually executes the PIF.
                    let device = pif.get_or_insert_with(|| {
                        let profile = ACTIVE_BOOT_CAPTURE.with(|slot| {
                            slot.borrow_mut()
                                .as_mut()
                                .expect("active state")
                                .device_profile()
                        });
                        fn64_abi::BootCapturePif::new(profile, fills.save)
                    });
                    let fault = |e: &fn64_abi::BootPifError| BootCaptureError::ExecutionFault {
                        pc,
                        detail: e.to_string(),
                    };
                    let vi_field = retired_instructions / instructions_per_vi_field;
                    let port0 = config.input_schedule.port0_read_data_response(vi_field);
                    device
                        .as_mut()
                        .map_err(|e| fault(e))?
                        .execute_with_port0(now, &mut ram, port0)
                        .map_err(|e| fault(&e))?;
                }
                // The write observer re-enters ACTIVE_BOOT_CAPTURE.
                for (i, word) in ram.as_chunks::<4>().0.iter().enumerate() {
                    mem.store_w(base + i as u64 * 4, u32::from_be_bytes(*word));
                }
            } else {
                let mut request = [0; 64];
                for (i, word) in request.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    *word = (mem.load_w(base + i as u64 * 4) as u32).to_be_bytes();
                }
                pif_latch.store(&mut ram, &request, now).map_err(|e| {
                    BootCaptureError::ExecutionFault { pc, detail: e.to_string() }
                })?;
            }
            ACTIVE_BOOT_CAPTURE.with(|slot| {
                let mut slot = slot.borrow_mut();
                let state = slot.as_mut().expect("active state");
                state.pif_ram = ram;
                if si.to_rdram {
                    state.record_write(si.dram_phys, 64);
                }
                state.mi_intr |= MI_INTR_SI;
            });
        }

        ACTIVE_BOOT_CAPTURE.with(|slot| {
            let borrow = slot.borrow();
            let state = borrow.as_ref().expect("active boot-capture state");
            // A unit whose store or DMA changed its own words (in resident
            // `boot` or in captured code) is self-overwriting and fails closed.
            // Note: later data-only reuse of a finished bootstrap stub in `boot`
            // (e.g. heap/framebuffer writes after jumping to an unpacked binary)
            // is permitted as long as the overwritten `boot` words are never
            // re-executed (re-execution fails closed at fetch above) and `boot`
            // is never trimmed below `boot_executed_max_pa`.
            if let Some(&physical_address) = boot_unit_words
                .iter()
                .chain(captured_words.iter())
                .find(|&&pa| {
                    state.unit_written_words.contains(&pa)
                        && ledger.word_changed(pa, mem.as_mut_slice())
                })
            {
                return Err(BootCaptureError::CapturedCodeOverwrittenDuringBoot {
                    physical_address,
                });
            }
            if !vector_saves.is_empty() {
                let resident = slot0_in_boot && pc >= boot_va_start && fetched.len() == 1;
                straight = if resident && previous_pc == pc.checked_sub(4) {
                    straight.saturating_add(1)
                } else {
                    u32::from(resident)
                };
                previous_pc = Some(pc);
                for save in &mut vector_saves {
                    save.observe(&state.unit_written_words, pc, straight, &ctx, &mem, &ledger);
                }
            }
            ledger.settle(
                Boundary {
                    number: boundary,
                    ran_captured_code: !captured_words.is_empty(),
                    written: &state.unit_written_words,
                    rdram: mem.as_mut_slice(),
                },
                BootImageContext {
                    boot_va: boot_va_span,
                    boot_phys: boot_phys_span,
                    boot_rom_bytes: boot_rom_slice,
                    boot_executed: &boot_executed,
                    boot_executed_max_pa,
                },
                &mut executed_by_pa,
                &mut observed_roots,
            )
        })?;

        let (count_written, compare_written) = ctx.take_cop0_timing_writes();
        if compare_written.is_some() {
            ctx.cop0_cause &= !CAUSE_IP7;
        }
        advance_deterministic_clocks(
            &mut ctx,
            &mut retired_instructions,
            &mut cop0_count_phase,
            fast_run.run.instructions,
            count_written.is_some(),
        );

        match fast_run.run.exit {
            BlockExit::ResolveCall { target_pc, .. }
            | BlockExit::ExecutableWriteResolveCall { target_pc, .. } => {
                last_was_call = true;
                pc = target_pc.get();
            }
            BlockExit::HostCall { vram, .. } => {
                last_was_call = true;
                pc = vram.get();
            }
            BlockExit::Transfer(next)
            | BlockExit::Checkpoint(next)
            | BlockExit::Yield(next) => {
                last_was_call = false;
                pc = next.pc.get();
            }
            BlockExit::ResolveTransfer { target_pc, .. } => {
                last_was_call = false;
                pc = target_pc.get();
            }
            BlockExit::ExecutableWrite { resume, .. } => {
                last_was_call = false;
                pc = resume.pc.get();
            }
            BlockExit::ImageChanged { at, .. } => {
                last_was_call = false;
                pc = at.pc.get();
            }
            BlockExit::WideTransfer { .. } => {
                return Err(BootCaptureError::ExecutionFault {
                    pc,
                    detail: format!("left the 32-bit address space for {:x?}", ctx.wide_pc),
                });
            }
            BlockExit::ThreadReturn => break,
            BlockExit::Fault(fault) | BlockExit::ExecutableWriteFault(fault) => {
                if let Some(model_fault) = ACTIVE_BOOT_CAPTURE
                    .with(|slot| slot.borrow().as_ref().and_then(|state| state.rsp_model_fault))
                {
                    return Err(BootCaptureError::RspTaskModelRefused {
                        pc,
                        detail: model_fault.to_string(),
                    });
                }
                if let Some(detail) = ACTIVE_BOOT_CAPTURE.with(|slot| {
                    slot.borrow()
                        .as_ref()
                        .and_then(|state| state.dom2_fault.clone())
                }) {
                    return Err(BootCaptureError::SaveDeviceRefused { detail });
                }
                let reached_rsp_launch = ACTIVE_BOOT_CAPTURE.with(|slot| {
                    slot.borrow()
                        .as_ref()
                        .is_some_and(|state| state.hit_rsp_or_rdp_launch)
                });
                if reached_rsp_launch {
                    if !executed_by_pa.is_empty() || ledger.has_superseded() {
                        // Non-boot code has already unpacked, executed, and reached its
                        // first RSP/RDP task submission; stop capture cleanly before
                        // unmodeled RSP microcode or RDP commands run.
                        break;
                    }
                    // An RSP/RDP task-launch MMIO write is a host capture boundary,
                    // never a VR4300 architectural exception (so it never vectors into
                    // a guest handler). Defer the fault until bank extraction: if boot
                    // already materialized a CFG-reachable non-boot code bank, capture
                    // stops cleanly; otherwise this returns the exact loud fault.
                    pending_rsp_launch_fault = Some((pc, fault.to_string()));
                    break;
                }
                let mut probe_ctx = ctx.clone();
                if let Some(vector) = fault.enter_exception(&mut probe_ctx) {
                    let vec_pc = vector.get();
                    if vector_installed(vec_pc) {
                        ctx = probe_ctx;
                        last_was_call = false;
                        pc = vec_pc;
                        continue;
                    }
                }
                return Err(BootCaptureError::ExecutionFault {
                    pc,
                    detail: fault.to_string(),
                });
            }
        }
    }

    let guest_written = ACTIVE_BOOT_CAPTURE.with(|slot| {
        let borrow = slot.borrow();
        let state = borrow.as_ref().expect("active boot-capture state");
        state.guest_written.clone()
    });
    let final_translation = TranslationSnapshot::capture(&ctx);
    let backing_view = BootBackingView {
        boot_va: boot_va_span,
        boot_phys: boot_phys_span,
        boot_rom_bytes: boot_rom_slice,
        guest_written: &guest_written,
        boot_executed: &boot_executed,
        boot_executed_max_pa,
    };

    // Seed `derive_boot_authority_roots` from the IPL3-adjusted hardware entry
    // point (handling CIC-6103/6106 load deltas and CIC-7102 hardcoded
    // 0x8000_0480) when it falls inside the proven boot span, or `boot_va_start`
    // for synthetic/non-standard boot headers whose entry point lies outside
    // the truncated copy.
    let adjusted_entry = Ipl3Build::identify(&rom.bytes)
        .checked_effective_boot_entry(rom.header.entry_point)
        .unwrap_or(rom.header.entry_point);
    let boot_entry_for_roots = if boot_va_span.contains(adjusted_entry) {
        adjusted_entry
    } else {
        boot_va_start
    };
    let fences = ledger.fences(&mem);
    let (live_banks, mut all_trimmed_in_boot_overwrites) =
        extract_captured_banks(&CapturedBankExtractionInput {
            mem: &mem,
            boot_rom_bytes: boot_rom_slice,
            boot_entry_point: boot_entry_for_roots,
            boot_executed_max_pa,
            backing_view: &backing_view,
            executed_by_pa: &executed_by_pa,
            observed_roots: observed_roots.addresses(),
            observed_boot_roots: &observed_boot_roots,
            final_translation: &final_translation,
            fences: &fences,
            ledger: &ledger,
        })?;
    all_trimmed_in_boot_overwrites.extend(ledger.trimmed_in_boot_overwrites().iter().copied());
    let trimmed_in_boot_overwrites = coalesce_va_words(&all_trimmed_in_boot_overwrites);
    let (banks, superseded_banks, executed_vas_by_bank) =
        ledger.finish(live_banks, &executed_by_pa)?;

    if banks.is_empty() {
        if let Some((fault_pc, detail)) = pending_rsp_launch_fault {
            return Err(BootCaptureError::ExecutionFault {
                pc: fault_pc,
                detail,
            });
        }
    }

    let rsp_launch_policy = config.rsp_launch_policy;
    let pif_save_read = pif
        .as_ref()
        .and_then(|res| res.as_ref().ok())
        .is_some_and(fn64_abi::BootCapturePif::contents_read);
    let (rsp_modeled_tasks, read) = ACTIVE_BOOT_CAPTURE.with(|slot| {
        let borrow = slot.borrow();
        let state = borrow.as_ref().expect("active boot-capture state");
        (
            state.sp_regs.modeled_tasks(),
            Unestablished {
                cold_sp: state.sp_scratchpad.cold_read(),
                save: state
                    .dom2
                    .as_ref()
                    .is_some_and(BootCaptureDom2::contents_read)
                    || pif_save_read,
                modeled_dpc: state.modeled_dpc_read,
                modeled_sp_readback: state.modeled_sp_readback_read,
            },
        )
    });
    let superseded_banks = u32::try_from(superseded_banks)
        .expect("superseded bank count fits within MAX_TOTAL_GENERATIONS");
    Ok(IsolatedRun {
        vector_saves,
        snapshot: BootCaptureRunSnapshotV1 {
            normalized_rom_sha256: rom.sha256.clone(),
            instruction_budget,
            retired_instructions,
            rsp_launch_policy,
            rsp_modeled_tasks,
            input_schedule: config.input_schedule,
            vi_cadence,
            superseded_banks,
            banks,
        },
        read,
        executed_vas_by_bank,
        observation: BootCaptureObservationV1 {
            guest_written: guest_written.clone(),
            guest_executed,
            unobservable_jump_chain_fetch,
        },
        guest_written,
        boot_executed_max_pa,
        trimmed_in_boot_overwrites,
    })
}

fn record_executed_word(
    virtual_pc: u32,
    physical_address: u32,
    translation: &TranslationSnapshot,
    boundary: u32,
    executed_by_pa: &mut BTreeMap<u32, ExecutedObservation>,
) -> Result<(), BootCaptureError> {
    if let Some(existing) = executed_by_pa.get_mut(&physical_address) {
        if existing.virtual_pc != virtual_pc {
            return Err(BootCaptureError::AliasedVirtualExecution {
                physical_address,
                first_va: existing.virtual_pc,
                second_va: virtual_pc,
            });
        }
        existing.last_run = boundary;
        return Ok(());
    }
    executed_by_pa.insert(
        physical_address,
        ExecutedObservation {
            virtual_pc,
            translation: translation.clone(),
            last_run: boundary,
        },
    );
    Ok(())
}

/// Commit a PI DMA at the instruction boundary and return its address latches.
fn apply_synchronous_pi_dma(
    rom_bytes: &[u8],
    mem: &mut Rdram<'_>,
    buffer: &mut PiBuffer,
    dma: PendingPiDma,
) -> Result<PiAddresses, BootCaptureError> {
    let out_of_bounds = || BootCaptureError::InvalidPiDma {
        cart_addr: dma.cart_addr,
        dram_phys: dma.dram_phys,
        len: dma.len,
    };
    let save_access = |access: &mut dyn FnMut(
        &mut BootCaptureDom2,
        Cycles,
    ) -> Result<(), fn64_abi::BootDom2Error>| {
        ACTIVE_BOOT_CAPTURE
            .with(|slot| {
                slot.borrow_mut()
                    .as_mut()
                    .expect("active boot-capture state")
                    .with_dom2(|dom2, now| access(dom2, now))
            })
            .map_err(|detail| BootCaptureError::SaveDeviceRefused { detail })
    };
    if dma.direction == DmaDirection::FromRdram {
        let read = PiRead::new(dma.dram_phys, dma.len);
        let target =
            PiBusTarget::decode_transfer(dma.cart_addr, read.sent()).ok_or_else(out_of_bounds)?;
        let PiBusTarget::Dom2Save(offset) = target else {
            return Err(out_of_bounds());
        };
        if dma.dram_phys + dma.len > MAX_BOOT_CAPTURE_RDRAM_BYTES
            || read.dram_end() > MAX_BOOT_CAPTURE_RDRAM_BYTES
        {
            return Err(out_of_bounds());
        }
        let ram = fn64_runtime::RdramViewMut::from_storage(mem.as_mut_slice());
        let data = read.read(&ram, buffer);
        save_access(&mut |dom2, now| dom2.write_dma(now, offset.0, &data))?;
        return Ok(read.addresses(dma.cart_addr));
    }
    let blocks = PiBlocks::new(dma.dram_phys, dma.len);
    let dram_end = blocks.written_end().unwrap_or(dma.dram_phys);
    if dram_end > MAX_BOOT_CAPTURE_RDRAM_BYTES {
        return Err(out_of_bounds());
    }
    let target =
        PiBusTarget::decode_transfer(dma.cart_addr, blocks.fetched()).ok_or_else(out_of_bounds)?;
    let fetched = match target {
        PiBusTarget::CartRom(RomOffset(start)) => {
            let end = start.checked_add(blocks.fetched()).ok_or_else(out_of_bounds)?;
            std::borrow::Cow::Borrowed(
                rom_bytes
                    .get(start as usize..end as usize)
                    .ok_or_else(out_of_bounds)?,
            )
        }
        PiBusTarget::Dom2Save(offset) => {
            let mut buf = vec![0; blocks.fetched() as usize];
            save_access(&mut |dom2, now| dom2.read_dma(now, offset.0, &mut buf))?;
            std::borrow::Cow::Owned(buf)
        }
        PiBusTarget::Dom1Addr3(Dom1Addr3Offset(offset)) => {
            let mut buf = vec![0; blocks.fetched() as usize];
            fill_open_bus_dma(PI_DOM1_ADDR3_BASE.wrapping_add(offset), &mut buf);
            std::borrow::Cow::Owned(buf)
        }
    };
    blocks.retain(buffer, 0, &fetched);
    for run in blocks.runs() {
        let raw = mem.as_mut_slice();
        let bytes = &fetched[run.fetched as usize..][..run.len as usize];
        for (phys, &byte) in (run.dram as usize..).zip(bytes) {
            raw[phys ^ 3] = byte;
        }
        notify_pi_dma_write(run.dram, run.len);
    }
    Ok(blocks.addresses(dma.cart_addr))
}

/// Commit a CPU-initiated SP DMA at the instruction boundary. RDRAM->SP marks
/// scratchpad words known; SP->RDRAM refuses unknown (RSP-produced) words and
/// attributes the RDRAM mutation as `WriterChannel::SpDma`.
fn apply_synchronous_sp_dma(
    mem: &mut Rdram<'_>,
    request: rsp_task_model::SpDmaRequest,
) -> Result<(), RspModelFault> {
    let words = request.words(MAX_BOOT_CAPTURE_RDRAM_BYTES)?;
    for word in words {
        let vaddr = 0xffff_ffff_8000_0000 | u64::from(word.dram_phys);
        match request.direction() {
            SpDmaDirection::RdramToSp => {
                let value = mem.load_w(vaddr) as u32;
                ACTIVE_BOOT_CAPTURE.with(|slot| {
                    if let Some(state) = slot.borrow_mut().as_mut() {
                        state.sp_scratchpad.write(word.sp_word_index, value);
                    }
                });
            }
            SpDmaDirection::SpToRdram => {
                let value = ACTIVE_BOOT_CAPTURE
                    .with(|slot| {
                        slot.borrow()
                            .as_ref()
                            .and_then(|state| state.sp_scratchpad.read(word.sp_word_index))
                    })
                    .ok_or(RspModelFault::UnknownScratchpadToRdram {
                        sp_mem_offset: (word.sp_word_index as u32) << 2,
                    })?;
                let raw = mem.as_mut_slice();
                for (byte_idx, byte) in value.to_be_bytes().into_iter().enumerate() {
                    raw[(word.dram_phys as usize + byte_idx) ^ 3] = byte;
                }
                notify_sp_dma_write(word.dram_phys, 4);
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ClaimedSpans<'a> {
    phys: &'a [PhysicalSpan],
    va: &'a [VirtualSpan],
}

impl ClaimedSpans<'_> {
    #[inline]
    fn contains_phys(&self, pa: RdramPhysAddr) -> bool {
        self.phys.iter().any(|span| span.contains(pa))
    }

    #[inline]
    fn contains_va(&self, addr: u32) -> bool {
        self.va.iter().any(|span| span.contains(addr))
    }
}

fn translate_va_to_exact_pa(
    translation_ctx: &RecompContext,
    boot_va: VirtualSpan,
    allow_in_boot_va: bool,
    candidate_pa: RdramPhysAddr,
    delta: i64,
) -> Option<u32> {
    let candidate_va = u32::try_from(i64::from(candidate_pa.get()) + delta).ok()?;
    if !allow_in_boot_va && boot_va.contains(candidate_va) {
        return None;
    }
    match translation_ctx.translate_instruction_address_diagnostic_v1(candidate_va) {
        Ok(translated) if translated == TranslatedInstructionAddress::new(candidate_pa.get()) => {
            Some(candidate_va)
        }
        _ => None,
    }
}

/// Minimum uninterrupted trailing zero-word run (`64 KiB`) before trimming a
/// captured bank's trailing all-zero BSS/framebuffer clear tail. Keeps normal
/// page-aligned padding intact while preventing multi-megabyte `bzero` loops
/// from bloating receipts or encroaching on adjacent address ranges.
const MIN_TRAILING_ZERO_BSS_TRIM_BYTES: u32 = 0x0001_0000;

/// Collect all authoritative outgoing 4-byte-aligned control-transfer targets
/// from `cfg` that leave `bank_va`, matching `banks::boot_pi_dma`'s authoritative
/// transfer extraction (direct calls/tails/branches plus value-set-resolved
/// indirect calls and jumps).
fn collect_cfg_external_targets(cfg: &Cfg, bank_va: VirtualSpan) -> BTreeSet<u32> {
    let mut external_targets = BTreeSet::new();
    let mut record = |target: u32| {
        if target.is_multiple_of(4) && !bank_va.contains(target) {
            external_targets.insert(target);
        }
    };
    for block in &cfg.blocks {
        match &block.terminator {
            BlockTerminator::Call { target, .. }
            | BlockTerminator::Tail { target }
            | BlockTerminator::UnconditionalBranch { target }
            | BlockTerminator::Branch { target, .. }
            | BlockTerminator::BranchLikely { target, .. } => record(*target),
            BlockTerminator::ResolvedIndirect { targets, .. } => {
                for &target in targets {
                    record(target);
                }
            }
            BlockTerminator::Fallthrough { .. }
            | BlockTerminator::UntakenBranch { .. }
            | BlockTerminator::Return
            | BlockTerminator::Indirect { .. }
            | BlockTerminator::Eret
            | BlockTerminator::Trap
            | BlockTerminator::InvalidInstruction { .. }
            | BlockTerminator::MissingDelaySlot { .. }
            | BlockTerminator::ProhibitedDelaySlot { .. }
            | BlockTerminator::RanOffEnd
            | BlockTerminator::DataFence { .. }
            | BlockTerminator::SelfReferentialBranch { .. } => {}
        }
    }
    external_targets
}

/// Trim trailing all-zero BSS/memset runs (`>= MIN_TRAILING_ZERO_BSS_TRIM_BYTES`)
/// beyond the last non-zero word, executed word, or seed root (preserving at
/// least two trailing words so a final branch/jump delay-slot `nop` stays intact).
fn trim_trailing_zero_bss_tail(
    geometry: &mut CapturedSpanGeometry,
    bytes: &mut Vec<u8>,
    min_required_va_end: u32,
) {
    let total_len = bytes.len();
    let Ok(total_len_u32) = u32::try_from(total_len) else {
        return;
    };
    if total_len_u32 < MIN_TRAILING_ZERO_BSS_TRIM_BYTES {
        return;
    }
    let mut last_nonzero_end = 0usize;
    for (word_idx, chunk) in bytes.chunks_exact(4).enumerate().rev() {
        if chunk != [0, 0, 0, 0] {
            last_nonzero_end = (word_idx + 1) * 4;
            break;
        }
    }
    let min_end_off = min_required_va_end
        .saturating_sub(geometry.virtual_span.start)
        .min(total_len_u32) as usize;
    let keep_end = last_nonzero_end
        .saturating_add(8)
        .max(min_end_off)
        .min(total_len)
        & !3;
    debug_assert!(keep_end > 0);
    if total_len.saturating_sub(keep_end) < MIN_TRAILING_ZERO_BSS_TRIM_BYTES as usize {
        return;
    }
    let keep_u32 = u32::try_from(keep_end).expect("keep_end <= total_len_u32");
    bytes.truncate(keep_end);
    // Invariant: `0 < keep_u32 <= geometry.{physical,virtual_span}.byte_len()`,
    // so both trimmed spans remain strictly non-empty and free of u32 overflow.
    geometry.physical =
        PhysicalSpan::try_new(geometry.physical.start, geometry.physical.start + keep_u32)
            .expect("trimmed physical span stays valid");
    geometry.virtual_span = VirtualSpan::try_new(
        geometry.virtual_span.start,
        geometry.virtual_span.start + keep_u32,
    )
    .expect("trimmed virtual span stays valid");
}

fn coalesce_va_words(words: &BTreeSet<u32>) -> Vec<(u32, u32)> {
    let mut intervals: Vec<(u32, u32)> = Vec::new();
    for &va in words {
        match intervals.last_mut() {
            Some((_, end)) if *end == va => *end = va.saturating_add(4),
            _ => intervals.push((va, va.saturating_add(4))),
        }
    }
    intervals
}

fn merge_va_intervals(a: &[(u32, u32)], b: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut all: Vec<(u32, u32)> = a.iter().chain(b.iter()).copied().collect();
    all.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(all.len());
    for (start, end) in all {
        if start >= end {
            continue;
        }
        match merged.last_mut() {
            Some((_, prev_end)) if start <= *prev_end => {
                *prev_end = (*prev_end).max(end);
            }
            _ => merged.push((start, end)),
        }
    }
    merged
}

fn record_trimmed_in_boot_overwrites(
    va_start: u32,
    phys_start: u32,
    trimmed_bytes: &[u8],
    backing_view: &BootBackingView<'_>,
    out: &mut BTreeSet<u32>,
) {
    for (word_idx, chunk) in trimmed_bytes.chunks_exact(4).enumerate() {
        let off = (word_idx as u32) * 4;
        let Some(va) = va_start.checked_add(off) else {
            break;
        };
        if !backing_view.boot_va.contains(va) {
            continue;
        }
        let Some(pa) = phys_start
            .checked_add(off)
            .and_then(RdramPhysAddr::from_word_aligned)
        else {
            continue;
        };
        let live_word = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        if backing_view
            .cold_boot_word(pa)
            .is_some_and(|cold| cold != live_word)
        {
            out.insert(va);
        }
    }
}

/// Trim leading all-zero BSS/memset runs on an in-boot-shadow span before the
/// first non-zero word, executed word, or seed root so a `bzero`'d `boot` `.bss`
/// region preceding an overlay does not encroach toward resident `boot` code.
/// Records any trimmed in-boot word whose cold IPL3 ROM bytes were non-zero
/// into `trimmed_overwrites` so admission rejects overwrites of resident code.
fn trim_leading_zero_bss_prefix(
    geometry: &mut CapturedSpanGeometry,
    bytes: &mut Vec<u8>,
    max_required_va_start: u32,
    backing_view: &BootBackingView<'_>,
    trimmed_overwrites: &mut BTreeSet<u32>,
) {
    let total_len = bytes.len();
    let Ok(total_len_u32) = u32::try_from(total_len) else {
        return;
    };
    let mut first_nonzero_off = total_len;
    for (word_idx, chunk) in bytes.chunks_exact(4).enumerate() {
        if chunk != [0, 0, 0, 0] {
            first_nonzero_off = word_idx * 4;
            break;
        }
    }
    let max_start_off = max_required_va_start
        .saturating_sub(geometry.virtual_span.start)
        .min(total_len_u32) as usize;
    let trim_end = first_nonzero_off.min(max_start_off) & !3;
    if trim_end == 0 || trim_end >= total_len {
        return;
    }
    let trim_u32 = u32::try_from(trim_end).expect("trim_end < total_len_u32");
    record_trimmed_in_boot_overwrites(
        geometry.virtual_span.start,
        geometry.physical.start,
        &bytes[..trim_end],
        backing_view,
        trimmed_overwrites,
    );
    bytes.drain(..trim_end);
    geometry.physical =
        PhysicalSpan::try_new(geometry.physical.start + trim_u32, geometry.physical.end)
            .expect("trimmed physical span stays valid");
    geometry.virtual_span = VirtualSpan::try_new(
        geometry.virtual_span.start + trim_u32,
        geometry.virtual_span.end,
    )
    .expect("trimmed virtual span stays valid");
}

/// Earliest protected word VA (`executed_vas`, `seed_roots`, reachable CFG
/// blocks/classified words, or resolved indirect/jump-table memory sources)
/// inside `draft`.
fn earliest_protected_in_boot_va(
    draft: &DraftCapturedBank,
    executed_by_pa: &BTreeMap<u32, ExecutedObservation>,
) -> Option<u32> {
    let va = draft.geometry.virtual_span;
    let phys = draft.geometry.physical;
    let mut executed_vas = BTreeSet::new();
    for (&pa, obs) in executed_by_pa.range(phys.start..phys.end) {
        let expected_va = va.start + (pa - phys.start);
        if obs.virtual_pc == expected_va {
            executed_vas.insert(expected_va);
        }
    }
    let seed_roots: Vec<u32> = draft.seed_roots.iter().copied().collect();
    let bank_label = captured_bank_name(va.start, 0);
    let analysis = reconcile::analyze_captured_bank_parts(
        &bank_label,
        va.start,
        va.end,
        &draft.bytes,
        &seed_roots,
        &executed_vas,
    );
    analysis.protected_words.iter().next().copied()
}

/// Trim demonstrably non-code leading material inside `boot_va` (such as
/// contiguous guest-written `boot` `.data`/`.bss`/heap words preceding an
/// in-boot-shadow overlay) strictly before the draft's earliest protected word
/// (`executed_vas`, `seed_roots`, reachable CFG blocks/classified words, and
/// indirect/jump-table memory sources). Never trims past `boot_va.end` and
/// never alters banks that do not overlap `boot_va`. Records every trimmed
/// in-boot word that differs from cold IPL3 ROM into `trimmed_overwrites` so
/// admission proves zero overlap with resident `boot` code, entries, branches,
/// or tables.
fn trim_in_boot_leading_non_code_prefix(
    draft: &mut DraftCapturedBank,
    executed_by_pa: &BTreeMap<u32, ExecutedObservation>,
    backing_view: &BootBackingView<'_>,
    trimmed_overwrites: &mut BTreeSet<u32>,
) {
    let boot_va = backing_view.boot_va;
    let va = draft.geometry.virtual_span;
    if !(va.start < boot_va.end && boot_va.start < va.end) {
        return;
    }
    let Some(first_protected) = earliest_protected_in_boot_va(draft, executed_by_pa) else {
        return;
    };
    let target_start = first_protected.min(boot_va.end) & !3;
    if target_start <= va.start || target_start >= va.end {
        return;
    }
    let trim_u32 = target_start - va.start;
    record_trimmed_in_boot_overwrites(
        va.start,
        draft.geometry.physical.start,
        &draft.bytes[..trim_u32 as usize],
        backing_view,
        trimmed_overwrites,
    );
    draft.bytes.drain(..trim_u32 as usize);
    draft.geometry.physical = PhysicalSpan::try_new(
        draft.geometry.physical.start + trim_u32,
        draft.geometry.physical.end,
    )
    .expect("trimmed in-boot physical span stays valid");
    draft.geometry.virtual_span = VirtualSpan::try_new(target_start, va.end)
        .expect("trimmed in-boot virtual span stays valid");
    debug_assert!(draft
        .seed_roots
        .iter()
        .all(|&r| draft.geometry.virtual_span.contains(r)));
}

struct DraftCapturedBank {
    geometry: CapturedSpanGeometry,
    bytes: Vec<u8>,
    seed_roots: BTreeSet<u32>,
    scanned_seed_count: usize,
}

impl DraftCapturedBank {
    fn into_bank(self) -> BootCaptureBankV1 {
        let bytes_sha256 = sha256_hex(&self.bytes);
        BootCaptureBankV1 {
            bank: captured_bank_name(self.geometry.virtual_span.start, 0),
            va_start: self.geometry.virtual_span.start,
            va_end: self.geometry.virtual_span.end,
            physical_start: self.geometry.physical.start,
            bytes_sha256,
            bytes: self.bytes,
            seed_roots: self.seed_roots.into_iter().collect(),
            generation: 0,
        }
    }
}

/// Verify that a Step-2 CFG-promoted target decodes as executable MIPS III code
/// rather than zero-filled BSS/padding or undecodable data: walk up to 16
/// straight-line words starting at `target_va` inside `[va_start, va_end)` and
/// check canonical fields through the first transfer, including its delay.
/// The runtime decoder ignores unused bits, so packed data can otherwise
/// appear to be a run of shifts leading to a direct call.
pub(crate) fn promoted_target_has_nonzero_valid_code(
    va_start: u32,
    bytes: &[u8],
    target_va: u32,
) -> bool {
    use crate::boot_tlb_alias::flow::reserved_fields;
    const MAX_LOOKAHEAD_WORDS: usize = 16;
    let Some(byte_len) = u32::try_from(bytes.len()).ok() else {
        return false;
    };
    let Some(va_end) = va_start.checked_add(byte_len) else {
        return false;
    };
    if target_va < va_start || target_va >= va_end || !target_va.is_multiple_of(4) {
        return false;
    }
    let read_word = |va: u32| -> Option<u32> {
        let off = usize::try_from(va.checked_sub(va_start)?).ok()?;
        let slice = bytes.get(off..off + 4)?;
        Some(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
    };
    let mut saw_nonzero = false;
    let mut pc = target_va;
    for _ in 0..MAX_LOOKAHEAD_WORDS {
        let Some(word) = read_word(pc) else {
            break;
        };
        let inst = decode(word);
        if word & reserved_fields(word) != 0 || inst.is_unassigned_encoding() {
            return false;
        }
        if word != 0 {
            saw_nonzero = true;
        }
        match classify_control(word) {
            ControlOp::Invalid { .. } => return false,
            ControlOp::Trap | ControlOp::Eret => return saw_nonzero,
            ControlOp::Plain => {
                let Some(next) = pc.checked_add(4) else {
                    break;
                };
                pc = next;
            }
            ControlOp::J { .. }
            | ControlOp::Jal { .. }
            | ControlOp::Jr { .. }
            | ControlOp::Jalr { .. }
            | ControlOp::UnconditionalBranch { .. }
            | ControlOp::UntakenBranch { .. }
            | ControlOp::Branch { .. }
            | ControlOp::BranchLikely { .. } => {
                let Some(delay_pc) = pc.checked_add(4) else {
                    return false;
                };
                let Some(delay_word) = read_word(delay_pc) else {
                    return false;
                };
                let delay_inst = decode(delay_word);
                if delay_word & reserved_fields(delay_word) != 0
                    || delay_inst.is_unassigned_encoding()
                    || delay_inst.is_prohibited_in_delay_slot()
                {
                    return false;
                }
                return saw_nonzero;
            }
        }
    }
    saw_nonzero
}

/// Whether Step 2 may add `target_va` to the seed roots of the existing live
/// `draft` that holds it. A word that ran in the draft is a root. A word that
/// never ran there must decode as code, and must not have run only in code
/// the draft has since replaced: a static transfer target proves what an
/// address held when it ran, not what a later load put there.
fn existing_draft_admits_promoted_root(
    draft: &DraftCapturedBank,
    target_va: u32,
    executed_by_pa: &BTreeMap<u32, ExecutedObservation>,
    ledger: &GenerationLedger,
) -> bool {
    let va_start = draft.geometry.virtual_span.start;
    let target_pa = draft.geometry.physical.start + (target_va - va_start);
    if executed_by_pa
        .get(&target_pa)
        .is_some_and(|obs| obs.virtual_pc == target_va)
    {
        return true;
    }
    promoted_target_has_nonzero_valid_code(va_start, &draft.bytes, target_va)
        && !ledger.ran_only_in_replaced_code(draft, target_va)
}

fn grow_backed_mapped_span(
    anchor_pa: RdramPhysAddr,
    anchor_va: u32,
    translation_ctx: &RecompContext,
    backing_view: &BootBackingView<'_>,
    claimed: ClaimedSpans<'_>,
    executed_by_pa: &BTreeMap<u32, ExecutedObservation>,
    fences: &[Fence],
) -> Option<CapturedSpanGeometry> {
    if claimed.contains_phys(anchor_pa) || claimed.contains_va(anchor_va) {
        return None;
    }
    // Only spans genuinely anchored inside `boot_va` (in-boot-shadow overlays)
    // may grow inside `boot_va`; anchors outside `boot_va` preserve the exact
    // `boot_va` boundary so adjacent writes inside `boot` never mutate
    // non-in-boot-shadow receipts.
    let allow_in_boot_va = backing_view.boot_va.contains(anchor_va);
    let delta = i64::from(anchor_va) - i64::from(anchor_pa.get());
    if translate_va_to_exact_pa(
        translation_ctx,
        backing_view.boot_va,
        allow_in_boot_va,
        anchor_pa,
        delta,
    ) != Some(anchor_va)
    {
        return None;
    }

    let barred = |next| {
        fences
            .iter()
            .any(|fence| fence.bars(next, anchor_pa, delta))
    };

    let mut span_phys_start = anchor_pa;
    while let Some(prev_pa) = span_phys_start.prev_word() {
        if claimed.contains_phys(prev_pa) || barred(prev_pa) {
            break;
        }
        let Some(prev_va) = translate_va_to_exact_pa(
            translation_ctx,
            backing_view.boot_va,
            allow_in_boot_va,
            prev_pa,
            delta,
        ) else {
            break;
        };
        if !backing_view.is_backed_for_capture(prev_pa, prev_va, allow_in_boot_va)
            || claimed.contains_va(prev_va)
        {
            break;
        }
        if executed_by_pa
            .get(&prev_pa.get())
            .is_some_and(|obs| obs.virtual_pc != prev_va)
        {
            break;
        }
        span_phys_start = prev_pa;
    }

    let mut span_phys_end = anchor_pa.get().checked_add(4)?;
    while let Some(next_pa) = RdramPhysAddr::from_word_aligned(span_phys_end) {
        if claimed.contains_phys(next_pa) || barred(next_pa) {
            break;
        }
        let Some(next_va) = translate_va_to_exact_pa(
            translation_ctx,
            backing_view.boot_va,
            allow_in_boot_va,
            next_pa,
            delta,
        ) else {
            break;
        };
        if !backing_view.is_backed_for_capture(next_pa, next_va, allow_in_boot_va)
            || claimed.contains_va(next_va)
        {
            break;
        }
        if executed_by_pa
            .get(&next_pa.get())
            .is_some_and(|obs| obs.virtual_pc != next_va)
        {
            break;
        }
        let Some(next_end) = span_phys_end.checked_add(4) else {
            break;
        };
        // Stop before `va_end` would overflow u32.
        let Some(va_start_cand) = u32::try_from(i64::from(span_phys_start.get()) + delta).ok()
        else {
            break;
        };
        if va_start_cand.checked_add(next_end - span_phys_start.get()).is_none() {
            break;
        }
        span_phys_end = next_end;
    }

    let physical = PhysicalSpan::try_new(span_phys_start.get(), span_phys_end)?;
    let va_start = u32::try_from(i64::from(physical.start) + delta).ok()?;
    let va_end = va_start.checked_add(physical.byte_len())?;
    let virtual_span = VirtualSpan::try_new(va_start, va_end)?;
    Some(CapturedSpanGeometry {
        physical,
        virtual_span,
    })
}

struct CapturedBankExtractionInput<'a> {
    mem: &'a Rdram<'a>,
    boot_rom_bytes: &'a [u8],
    boot_entry_point: u32,
    boot_executed_max_pa: Option<u32>,
    backing_view: &'a BootBackingView<'a>,
    executed_by_pa: &'a BTreeMap<u32, ExecutedObservation>,
    observed_roots: &'a BTreeSet<u32>,
    observed_boot_roots: &'a BTreeSet<u32>,
    final_translation: &'a TranslationSnapshot,
    fences: &'a [Fence],
    ledger: &'a GenerationLedger,
}

/// Step 1: Partition executed non-boot physical words (guest-written RDRAM,
/// overlays written over `boot`'s unexecuted tail, and IPL3 boot physical words
/// executed through a non-boot TLB/KSEG1 alias) into maximal contiguously
/// VA-mapped sub-spans under each anchor's live pre-execution translation state.
fn executed_span_drafts(
    mem: &Rdram<'_>,
    backing_view: &BootBackingView<'_>,
    executed_by_pa: &BTreeMap<u32, ExecutedObservation>,
    observed_roots: &BTreeSet<u32>,
    fences: &[Fence],
    trimmed_overwrites: &mut BTreeSet<u32>,
) -> Result<Vec<DraftCapturedBank>, BootCaptureError> {
    let mut drafts: Vec<DraftCapturedBank> = Vec::new();
    let mut claimed_phys: Vec<PhysicalSpan> = Vec::new();
    let mut claimed_va: Vec<VirtualSpan> = Vec::new();

    for (&anchor_pa_raw, anchor_obs) in executed_by_pa {
        let Some(anchor_pa) = RdramPhysAddr::from_word_aligned(anchor_pa_raw) else {
            continue;
        };
        let claimed = ClaimedSpans {
            phys: &claimed_phys,
            va: &claimed_va,
        };
        if claimed.contains_phys(anchor_pa) {
            continue;
        }
        if claimed.contains_va(anchor_obs.virtual_pc) {
            return Err(BootCaptureError::OverlappingVirtualSpans {
                first: format!("va@0x{:08x}", anchor_obs.virtual_pc),
                second: format!("physical@0x{anchor_pa_raw:08x}"),
            });
        }
        let translation_ctx = anchor_obs.translation.to_recomp_context();
        let Some(mut geometry) = grow_backed_mapped_span(
            anchor_pa,
            anchor_obs.virtual_pc,
            &translation_ctx,
            backing_view,
            claimed,
            executed_by_pa,
            fences,
        ) else {
            return Err(BootCaptureError::OverlappingPhysicalSpans {
                first: format!("physical@0x{anchor_pa_raw:08x}"),
                second: format!("va@0x{:08x}", anchor_obs.virtual_pc),
            });
        };

        let mut bytes =
            mem.copy_physical_bytes(geometry.physical.start, geometry.physical.byte_len());
        let mut min_required_va_end = anchor_obs.virtual_pc.saturating_add(8);
        let mut max_required_va_start = anchor_obs.virtual_pc;
        for (&pa, obs) in executed_by_pa.range(geometry.physical.start..geometry.physical.end) {
            let expected_va = geometry.virtual_span.start + (pa - geometry.physical.start);
            if obs.virtual_pc == expected_va {
                min_required_va_end = min_required_va_end.max(expected_va.saturating_add(8));
                max_required_va_start = max_required_va_start.min(expected_va);
            }
        }
        if let Some(&first_root) = observed_roots
            .range(geometry.virtual_span.start..geometry.virtual_span.end)
            .next()
        {
            max_required_va_start = max_required_va_start.min(first_root);
        }
        if let Some(&last_root) = observed_roots
            .range(geometry.virtual_span.start..geometry.virtual_span.end)
            .next_back()
        {
            min_required_va_end = min_required_va_end.max(last_root.saturating_add(8));
        }
        trim_trailing_zero_bss_tail(&mut geometry, &mut bytes, min_required_va_end);
        if geometry.virtual_span.start < backing_view.boot_va.end
            && backing_view.boot_va.start < geometry.virtual_span.end
        {
            trim_leading_zero_bss_prefix(
                &mut geometry,
                &mut bytes,
                max_required_va_start,
                backing_view,
                trimmed_overwrites,
            );
        }

        let va_start = geometry.virtual_span.start;
        let va_end = geometry.virtual_span.end;
        let mut seed_roots: BTreeSet<u32> = observed_roots
            .range(va_start..va_end)
            .copied()
            .collect();
        if seed_roots.is_empty() {
            seed_roots.insert(anchor_obs.virtual_pc);
        }

        claimed_phys.push(geometry.physical);
        claimed_va.push(geometry.virtual_span);
        drafts.push(DraftCapturedBank {
            geometry,
            bytes,
            seed_roots,
            scanned_seed_count: 0,
        });
    }
    Ok(drafts)
}

fn extract_captured_banks(
    input: &CapturedBankExtractionInput<'_>,
) -> Result<(Vec<BootCaptureBankV1>, BTreeSet<u32>), BootCaptureError> {
    let mem = input.mem;
    let boot_rom_bytes = input.boot_rom_bytes;
    let boot_entry_point = input.boot_entry_point;
    let boot_executed_max_pa = input.boot_executed_max_pa;
    let backing_view = input.backing_view;
    let executed_by_pa = input.executed_by_pa;
    let observed_roots = input.observed_roots;
    let observed_boot_roots = input.observed_boot_roots;
    let final_translation = input.final_translation;

    let fences = input.fences;
    let mut trimmed_overwrites = BTreeSet::new();
    let mut drafts = executed_span_drafts(
        mem,
        backing_view,
        executed_by_pa,
        observed_roots,
        fences,
        &mut trimmed_overwrites,
    )?;
    let mut claimed_phys: Vec<PhysicalSpan> =
        drafts.iter().map(|draft| draft.geometry.physical).collect();
    let mut claimed_va: Vec<VirtualSpan> = drafts
        .iter()
        .map(|draft| draft.geometry.virtual_span)
        .collect();

    // Step 2: Deterministic value-set-closed CFG-reachability promotion over
    // backed & final-TLB-mapped RDRAM spans. Reuses `derive_boot_authority_roots`
    // (recovering `osCreateThread` / semantic-callback entries in `boot`) and
    // `build_cfg_value_set_closed` (resolving direct transfers and switch/indirect
    // targets) across `boot` and all captured banks to a fixed point.
    let final_ctx = final_translation.to_recomp_context();
    let boot_prefix_end = drafts
        .iter()
        .filter(|draft| {
            draft.geometry.virtual_span.start < backing_view.boot_va.end
                && backing_view.boot_va.start < draft.geometry.virtual_span.end
        })
        .map(|draft| {
            earliest_protected_in_boot_va(draft, executed_by_pa)
                .map_or(draft.geometry.virtual_span.start, |first| {
                    first.min(backing_view.boot_va.end)
                })
        })
        .min()
        .filter(|&split| {
            split > backing_view.boot_va.start
                && boot_entry_point < split
                && boot_executed_max_pa
                    .is_none_or(|max_pa| max_pa < backing_view.boot_phys.start + (split - backing_view.boot_va.start))
        })
        .unwrap_or(backing_view.boot_va.end);
    let boot_scan_va = VirtualSpan::try_new(backing_view.boot_va.start, boot_prefix_end)
        .expect("validated boot scan VA prefix");
    let boot_scan_bytes =
        &boot_rom_bytes[..(boot_prefix_end - backing_view.boot_va.start) as usize];

    let mut boot_roots_set: BTreeSet<u32> = observed_boot_roots
        .iter()
        .copied()
        .filter(|&root| boot_scan_va.contains(root))
        .collect();
    let Some(derived_boot_roots) = derive_boot_authority_roots(
        boot_scan_bytes,
        boot_scan_va.start,
        boot_scan_va.end,
        boot_entry_point,
    ) else {
        return Err(BootCaptureError::BootAuthorityRootDerivationFailed);
    };
    boot_roots_set.extend(derived_boot_roots);
    let boot_roots_vec: Vec<u32> = boot_roots_set.into_iter().collect();
    let boot_closure = build_cfg_value_set_closed(
        BOOT_BANK,
        boot_scan_bytes,
        boot_scan_va.start,
        &boot_roots_vec,
    );
    let mut pending_targets = collect_cfg_external_targets(&boot_closure.cfg, boot_scan_va);
    // Also check direct/resolved calls inside `boot_scan_va` that land on
    // guest-modified, unexecuted words of `boot`'s tail (in case capture stopped
    // before executing the overlay directly).
    for block in &boot_closure.cfg.blocks {
        let mut check_in_boot_override = |target: u32| {
            if !target.is_multiple_of(4) || !boot_scan_va.contains(target) {
                return;
            }
            let Ok(translated) = final_ctx.translate_instruction_address_diagnostic_v1(target)
            else {
                return;
            };
            let Some(pa) = RdramPhysAddr::from_word_aligned(translated.get()) else {
                return;
            };
            if backing_view.is_backed_for_capture(pa, target, true) {
                let live_bytes = mem.copy_physical_bytes(pa.get(), 4);
                let live_word = u32::from_be_bytes([
                    live_bytes[0],
                    live_bytes[1],
                    live_bytes[2],
                    live_bytes[3],
                ]);
                if backing_view
                    .cold_boot_word(pa)
                    .is_some_and(|cold| cold != live_word)
                {
                    pending_targets.insert(target);
                }
            }
        };
        match &block.terminator {
            BlockTerminator::Call { target, .. } | BlockTerminator::Tail { target } => {
                check_in_boot_override(*target);
            }
            BlockTerminator::ResolvedIndirect { targets, .. } => {
                for &target in targets {
                    check_in_boot_override(target);
                }
            }
            _ => {}
        }
    }

    let scan_draft = |draft: &mut DraftCapturedBank,
                      executed_by_pa: &BTreeMap<u32, ExecutedObservation>|
     -> BTreeSet<u32> {
        let mut seeds = draft.seed_roots.clone();
        let phys = draft.geometry.physical;
        let va = draft.geometry.virtual_span;
        for (&pa, obs) in executed_by_pa.range(phys.start..phys.end) {
            let expected_va = va.start + (pa - phys.start);
            if obs.virtual_pc == expected_va {
                seeds.insert(expected_va);
            }
        }
        let seeds_vec: Vec<u32> = seeds.into_iter().collect();
        let bank_label = format!("boot_capture_{:08x}", va.start);
        let closure = build_cfg_value_set_closed(&bank_label, &draft.bytes, va.start, &seeds_vec);
        draft.scanned_seed_count = draft.seed_roots.len();
        collect_cfg_external_targets(&closure.cfg, va)
    };

    // Run batched fixed-point rounds so each bank executes `build_cfg_value_set_closed`
    // at most once per round (never O(N^2) when a bank receives many incoming roots).
    // Termination is guaranteed because every external target is processed at most once
    // (`processed_external_targets`), and a subsequent round only runs when at least one
    // new bank or seed root was admitted.
    let mut processed_external_targets = BTreeSet::new();
    loop {
        let mut round_targets = BTreeSet::new();
        for draft in &mut drafts {
            if draft.seed_roots.len() > draft.scanned_seed_count {
                round_targets.extend(scan_draft(draft, executed_by_pa));
            }
        }
        pending_targets.extend(round_targets);
        if pending_targets.is_empty() {
            break;
        }

        let batch = std::mem::take(&mut pending_targets);
        let mut added_bank = false;
        for target_va in batch {
            if !processed_external_targets.insert(target_va) {
                continue;
            }
            if !target_va.is_multiple_of(4) {
                continue;
            }
            if let Some(existing_idx) = drafts
                .iter()
                .position(|d| d.geometry.virtual_span.contains(target_va))
            {
                if existing_draft_admits_promoted_root(
                    &drafts[existing_idx],
                    target_va,
                    executed_by_pa,
                    input.ledger,
                ) {
                    drafts[existing_idx].seed_roots.insert(target_va);
                }
                continue;
            }

            let Ok(translated) = final_ctx.translate_instruction_address_diagnostic_v1(target_va)
            else {
                continue;
            };
            let Some(target_pa) = RdramPhysAddr::from_word_aligned(translated.get()) else {
                continue;
            };
            let target_in_boot_va = backing_view.boot_va.contains(target_va);
            if !backing_view.is_backed_for_capture(target_pa, target_va, target_in_boot_va) {
                continue;
            }
            if target_in_boot_va {
                let live_bytes = mem.copy_physical_bytes(target_pa.get(), 4);
                let live_word = u32::from_be_bytes([
                    live_bytes[0],
                    live_bytes[1],
                    live_bytes[2],
                    live_bytes[3],
                ]);
                if backing_view
                    .cold_boot_word(target_pa)
                    .is_none_or(|cold| cold == live_word)
                {
                    continue;
                }
            }
            let claimed = ClaimedSpans {
                phys: &claimed_phys,
                va: &claimed_va,
            };
            let Some(mut geometry) = grow_backed_mapped_span(
                target_pa,
                target_va,
                &final_ctx,
                backing_view,
                claimed,
                executed_by_pa,
                fences,
            ) else {
                continue;
            };

            let mut bytes =
                mem.copy_physical_bytes(geometry.physical.start, geometry.physical.byte_len());
            let mut min_required_va_end = target_va.saturating_add(8);
            let mut max_required_va_start = target_va;
            if let Some(&first_root) = observed_roots
                .range(geometry.virtual_span.start..geometry.virtual_span.end)
                .next()
            {
                max_required_va_start = max_required_va_start.min(first_root);
            }
            if let Some(&last_root) = observed_roots
                .range(geometry.virtual_span.start..geometry.virtual_span.end)
                .next_back()
            {
                min_required_va_end = min_required_va_end.max(last_root.saturating_add(8));
            }
            let mut step2_trimmed = BTreeSet::new();
            trim_trailing_zero_bss_tail(&mut geometry, &mut bytes, min_required_va_end);
            if geometry.virtual_span.start < backing_view.boot_va.end
                && backing_view.boot_va.start < geometry.virtual_span.end
            {
                trim_leading_zero_bss_prefix(
                    &mut geometry,
                    &mut bytes,
                    max_required_va_start,
                    backing_view,
                    &mut step2_trimmed,
                );
            }
            let va_start = geometry.virtual_span.start;
            let va_end = geometry.virtual_span.end;
            // Require the promoted target entry to decode as non-zero valid MIPS III
            // instructions before admitting a written span as executable code.
            if !promoted_target_has_nonzero_valid_code(va_start, &bytes, target_va) {
                continue;
            }
            trimmed_overwrites.extend(step2_trimmed);

            let mut seed_roots: BTreeSet<u32> = observed_roots
                .range(va_start..va_end)
                .copied()
                .collect();
            seed_roots.insert(target_va);

            claimed_phys.push(geometry.physical);
            claimed_va.push(geometry.virtual_span);
            drafts.push(DraftCapturedBank {
                geometry,
                bytes,
                seed_roots,
                scanned_seed_count: 0,
            });
            added_bank = true;
        }
        let has_unscanned_seeds = drafts
            .iter()
            .any(|d| d.seed_roots.len() > d.scanned_seed_count);
        if !added_bank && !has_unscanned_seeds {
            break;
        }
    }

    for draft in &mut drafts {
        trim_in_boot_leading_non_code_prefix(
            draft,
            executed_by_pa,
            backing_view,
            &mut trimmed_overwrites,
        );
    }

    Ok((
        drafts.into_iter().map(DraftCapturedBank::into_bank).collect(),
        trimmed_overwrites,
    ))
}

/// Whether IPL3 leaves RSP output anywhere in this physical span, after the
/// cartridge copy and before the entry point runs.
pub fn ipl3_rsp_writeback_overlaps(rom: &[u8], physical: std::ops::Range<u32>) -> bool {
    fn64_abi::Ipl3RspWriteback::from_rom(rom)
        .is_some_and(|writeback| writeback.overlapping_row(physical).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block_pack::{emit_validated_block_pack_v2, materialize_block_pack_with_facts};
    use crate::closure::{classified_destinations, scoreboard, DestinationReason};
    use crate::rom::normalize;
    use crate::snapshot::{
        compose_materialized_banks_validated_v2_with_limits, MaterializedBankInput,
        MultiBankCompositionLimits,
    };

    #[test]
    fn capture_seeds_exactly_the_boot_harness_ipl_globals_for_every_build() {
        for tv_type in [TvType::Pal, TvType::Ntsc, TvType::Mpal] {
            for ipl3 in fn64_runtime::Ipl3Build::RECOGNIZED
                .into_iter()
                .chain([fn64_runtime::Ipl3Build::Unrecognized])
            {
                // A non-zero fill makes every zero-valued word an observable store.
                let mut capture_backing = vec![0xa5u8; RDRAM_LEN];
                {
                    let mut mem = Rdram::new(&mut capture_backing);
                    seed_ipl_boot_globals(&mut mem, tv_type, ipl3);
                }
                let mut harness_backing = vec![0xa5u8; RDRAM_LEN];
                IplBootGlobals::cold(tv_type, ipl3).install(&mut harness_backing);
                assert_eq!(
                    capture_backing[..0x400],
                    harness_backing[..0x400],
                    "low-memory IPL globals differ for {tv_type:?} / {ipl3:?}"
                );
            }
        }
        let mut backing = vec![0u8; RDRAM_LEN];
        let mut mem = Rdram::new(&mut backing);
        seed_ipl_boot_globals(&mut mem, TvType::Pal, fn64_runtime::Ipl3Build::Cic6105Or7105);
        assert_eq!(mem.load_w(0xffff_ffff_8000_0300) as u32, TvType::Pal as u32);
        assert_eq!(mem.load_w(0xffff_ffff_8000_0310) as u32, 6105);
        assert_eq!(mem.load_w(0xffff_ffff_8000_03f0) as u32, RDRAM_LEN as u32);
    }

    #[test]
    fn capture_resolves_pal_ntsc_mpal_tv_type_from_destination_byte_safely() {
        assert_eq!(resolve_rom_tv_type(&[]), TvType::Ntsc);
        assert_eq!(resolve_rom_tv_type(&[0u8; 0x3e]), TvType::Ntsc);
        for (code, expected) in [
            (b'P', TvType::Pal),
            (b'F', TvType::Pal),
            (b'X', TvType::Pal),
            (b'Y', TvType::Pal),
            (b'D', TvType::Pal),
            (b'E', TvType::Ntsc),
            (b'J', TvType::Ntsc),
            (b'B', TvType::Mpal),
            (b'A', TvType::Ntsc),
            (0x00, TvType::Ntsc),
            (0xff, TvType::Ntsc),
        ] {
            let mut rom = vec![0u8; 0x40];
            rom[0x3e] = code;
            assert_eq!(
                resolve_rom_tv_type(&rom),
                expected,
                "destination code 0x{code:02x}"
            );
        }
    }

    const XOR_KEY: u8 = 0x5a;

    fn put_u32(buf: &mut [u8], offset: usize, word: u32) {
        buf[offset..offset + 4].copy_from_slice(&word.to_be_bytes());
    }

    /// Encode an RLE + XOR byte stream: repeated pairs `(count, byte ^ XOR_KEY)`,
    /// terminated by `count = 0`. Each pair has a word of its own, because LBU
    /// reaches only the first halfword of a cartridge word.
    fn encode_xor_rle(raw: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut idx = 0usize;
        while idx < raw.len() {
            let value = raw[idx];
            let mut run = 1usize;
            while idx + run < raw.len() && raw[idx + run] == value && run < 255 {
                run += 1;
            }
            out.push(run as u8);
            out.push(value ^ XOR_KEY);
            out.extend([0xee; 2]);
            idx += run;
        }
        out.push(0);
        while !out.len().is_multiple_of(4) {
            out.push(0);
        }
        out
    }

    /// Construct a 100% synthetic `.z64` ROM whose `boot` stub at `0x8000_0400`
    /// decodes an XOR+RLE compressed MIPS III routine from `ROM 0x2000`
    /// (`0xb000_2000`) into `RDRAM 0x8020_0000`, executes `cache` synchronization,
    /// and jumps to `0x8020_0000`.
    fn synthetic_compressed_loader_rom() -> (NormalizedRom, Vec<u8>) {
        // Decompressed payload placed at `0x8020_0000` (7 words = 28 bytes),
        // including an internal conditional branch so static CFG closure must
        // cover both taken and untaken paths inside the captured bank:
        //   0x8020_0000: addiu $v0, $zero, 42      (0x2402_002a)
        //   0x8020_0004: beq   $v0, $zero, +2      (0x1040_0002) -> 0x8020_0010
        //   0x8020_0008: nop                       (0x0000_0000)
        //   0x8020_000c: addiu $v0, $v0, 1         (0x2442_0001)
        //   0x8020_0010: jr    $ra                 (0x03e0_0008)
        //   0x8020_0014: nop                       (0x0000_0000)
        let payload_words: [u32; 6] = [
            0x2402_002a,
            0x1040_0002,
            0x0000_0000,
            0x2442_0001,
            0x03e0_0008,
            0x0000_0000,
        ];
        let payload_bytes: Vec<u8> = payload_words
            .iter()
            .flat_map(|w| w.to_be_bytes())
            .collect();
        let compressed = encode_xor_rle(&payload_bytes);

        // Boot loader at ROM `0x1000` (VA `0x8000_0400`):
        //   0x8000_0400: addiu $sp, $sp, -16       (0x27bd_fff0)
        //   0x8000_0404: sw    $ra, 12($sp)        (0xafbf_000c)  [writes stack: must NOT become a code bank]
        //   0x8000_0408: lui   $a0, 0xb000         (0x3c04_b000)
        //   0x8000_040c: ori   $a0, $a0, 0x2000    (0x3484_2000)  [$a0 = 0xb000_2000]
        //   0x8000_0410: lui   $a1, 0x8020         (0x3c05_8020)  [$a1 = 0x8020_0000]
        //   loop (0x8000_0414):
        //   0x8000_0414: lbu   $t0, 0($a0)         (0x9088_0000)  [count]
        //   0x8000_0418: beq   $t0, $zero, done    (0x1100_0008)  [-> 0x8000_043c]
        //   0x8000_041c: nop                       (0x0000_0000)
        //   0x8000_0420: lbu   $t1, 1($a0)         (0x9089_0001)  [encoded byte]
        //   0x8000_0424: xori  $t1, $t1, 0x005a    (0x3929_005a)  [byte ^ XOR_KEY]
        //   0x8000_0428: addiu $a0, $a0, 4         (0x2484_0004)
        //   inner (0x8000_042c):
        //   0x8000_042c: sb    $t1, 0($a1)         (0xa0a9_0000)
        //   0x8000_0430: addiu $t0, $t0, -1        (0x2508_ffff)
        //   0x8000_0434: bne   $t0, $zero, inner   (0x1500_fffd)  [-> 0x8000_042c]
        //   0x8000_0438: addiu $a1, $a1, 1         (0x24a5_0001)  [delay slot]
        //   0x8000_043c: b     loop                (0x1000_fff5)  [wait: adjust branch target!]
        // Let's make `beq $t0, $zero, done` jump to `0x8000_0444`:
        //   offset from 0x8000_041c to 0x8000_0444 is (0x44 - 0x1c) / 4 = 0x28 / 4 = 10 (0x000a).
        //   And at 0x8000_043c: `j 0x8000_0414` (0x0800_0105), 0x8000_0440: `nop`.
        //   done (0x8000_0444):
        //   0x8000_0444: cache 0x10, -4($a1)       (0xbcb0_fffc)  [Hit Invalidate I-cache]
        //   0x8000_0448: lw    $ra, 12($sp)        (0x8fbf_000c)
        //   0x8000_044c: addiu $sp, $sp, 16        (0x27bd_0010)
        //   0x8000_0450: j     0x8020_0000         (0x0808_0000)
        //   0x8000_0454: nop                       (0x0000_0000)
        let boot_words: [u32; 22] = [
            0x27bd_fff0,
            0xafbf_000c,
            0x3c04_b000,
            0x3484_2000,
            0x3c05_8020,
            0x9088_0000,
            0x1100_000a,
            0x0000_0000,
            0x9089_0001,
            0x3929_005a,
            0x2484_0004,
            0xa0a9_0000,
            0x2508_ffff,
            0x1500_fffd,
            0x24a5_0001,
            0x0800_0105,
            0x0000_0000,
            0xbcb0_fffc,
            0x8fbf_000c,
            0x27bd_0010,
            0x0808_0000,
            0x0000_0000,
        ];

        let mut raw = vec![0u8; 0x3000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, 0x8000_0400);
        raw[0x20..0x28].copy_from_slice(b"SYNTH765");
        for (i, &word) in boot_words.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + i * 4, word);
        }
        raw[0x2000..0x2000 + compressed.len()].copy_from_slice(&compressed);

        let rom = normalize(&raw).expect("valid synthetic z64");
        (rom, payload_bytes)
    }

    fn seed_synthetic_boot_bank_facts(facts: &mut FactDb) {
        let mapping = facts.insert(Fact::RomMapping {
            bank: BOOT_BANK.to_owned(),
            rom_space: RomAddressSpace::Physical,
            rom_start: 0x1000,
            rom_end: 0x2000,
            va_start: 0x8000_0400,
            va_end: 0x8000_1400,
        });
        facts
            .conclude(
                format!("bank:{BOOT_BANK}"),
                ProofState::Proven,
                vec![mapping],
                "synthetic_boot_copy",
            )
            .unwrap();
        let entry = BankAddr::new(BOOT_BANK, 0x8000_0400);
        let claim = facts.insert(Fact::FunctionEntryClaim {
            target: entry.clone(),
            detector: CandidateDetector::HardwareEntrypoint,
            evidence: FunctionEntryEvidence::RomHeaderEntrypoint,
            proposed_state: ProofState::Proven,
        });
        facts
            .conclude(
                function_entry_subject(&entry),
                ProofState::Proven,
                vec![mapping, claim],
                "synthetic_boot_entry",
            )
            .unwrap();
    }

    #[test]
    fn a_captured_pi_dma_leaves_the_hole_of_a_misaligned_first_block() {
        let rom: Vec<u8> = (1..=16).collect();
        let mut bytes = [0u8; 32];
        let mut mem = Rdram::new(&mut bytes);
        let dma = PendingPiDma {
            dram_phys: 0x12,
            cart_addr: 0x1000_0002,
            len: 5,
            direction: DmaDirection::ToRdram,
        };
        let next = apply_synchronous_pi_dma(&rom, &mut mem, &mut [0; 128], dma).unwrap();
        assert_eq!((next.cart, next.dram), (0x1000_0008, 0x18));
        let written: Vec<u8> = (0x10..0x18).map(|at| mem.as_mut_slice()[at ^ 3]).collect();
        assert_eq!(written, [0, 0, 3, 4, 5, 0, 0, 0]);
    }

    #[test]
    fn the_capture_answers_the_pi_bus_from_any_halfword() {
        for (phys, starts) in [
            (0x0400_0002, false),
            (0x0500_0002, true),
            (0x1000_0002, true),
            (0x1000_0001, false),
            (0x1fc0_07c2, false),
            (0x1fd0_0002, true),
        ] {
            assert_eq!(is_boot_capture_word_start(phys), starts, "{phys:#x}");
            assert!(is_boot_capture_word_start(phys & !3));
        }
    }

    #[test]
    fn synthetic_compressed_loader_end_to_end_determinism_and_composition() {
        let (rom, expected_payload) = synthetic_compressed_loader_rom();

        // (a) Negative baseline: static discovery alone cannot recover the XOR+RLE
        //     stream and classifies `0x8020_0000` as `OutsideAllMappings`.
        let auto = crate::run_discovery_auto(&rom.bytes).unwrap();
        assert!(auto.facts.proven_rom_mappings().is_empty());
        let mut baseline_facts = auto.facts.clone();
        seed_synthetic_boot_bank_facts(&mut baseline_facts);
        let boot_roots = [0x8000_0400u32];
        let baseline_composed = compose_materialized_banks_validated_v2_with_limits(
            &rom,
            &baseline_facts,
            &[MaterializedBankInput {
                bank: BOOT_BANK,
                va_start: 0x8000_0400,
                bytes: &rom.bytes[0x1000..0x2000],
                seed_roots: &boot_roots,
            }],
            MultiBankCompositionLimits::default(),
        )
        .unwrap();
        let baseline_board = scoreboard(baseline_composed.snapshots());
        assert_eq!(baseline_board.unsupported, 1);
        let unsupported: Vec<_> = classified_destinations(baseline_composed.snapshots())
            .into_iter()
            .filter(|d| d.reason == DestinationReason::OutsideAllMappings)
            .collect();
        assert_eq!(unsupported.len(), 1);
        assert_eq!(unsupported[0].va, 0x8020_0000);

        // (b) Two-run deterministic boot capture extracts `0x8020_0000` with
        //     exact decompressed bytes and excludes stack writes.
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(4_096),
        )
        .unwrap();
        validate_boot_capture_receipt(&receipt, &rom).unwrap();
        assert_eq!(receipt.schema, BOOT_CAPTURE_RECEIPT_SCHEMA_V1);
        assert_eq!(receipt.deterministic_runs, 2);
        assert_eq!(receipt.banks.len(), 1);
        let captured = &receipt.banks[0];
        assert_eq!(captured.bank, "boot_capture_80200000");
        assert_eq!(captured.va_start, 0x8020_0000);
        assert_eq!(
            captured.va_end,
            0x8020_0000 + expected_payload.len() as u32
        );
        assert_eq!(captured.physical_start, 0x0020_0000);
        assert_eq!(captured.bytes, expected_payload);
        assert_eq!(captured.bytes_sha256, sha256_hex(&expected_payload));
        assert_eq!(captured.seed_roots, vec![0x8020_0000]);

        // Play-time SHA-256 verification helper accepts exact bytes and traps on 1-bit drift.
        verify_live_rdram_against_boot_capture_bank(captured, &expected_payload).unwrap();
        let mut drifted = expected_payload.clone();
        drifted[0] ^= 0x01;
        assert!(matches!(
            verify_live_rdram_against_boot_capture_bank(captured, &drifted),
            Err(BootCaptureError::LiveVerificationDigestMismatch { .. })
        ));

        // (c) Negative control: mutating 1 byte between Run 1 and Run 2 fails loudly
        //     with `Err(BootCaptureError::NonDeterministicCapture { .. })`.
        let run1 = execute_boot_capture_run(&rom, BootCaptureConfigV1::stop_at_first_launch(4_096)).unwrap();
        let mut run2_mutated = execute_boot_capture_run(&rom, BootCaptureConfigV1::stop_at_first_launch(4_096)).unwrap();
        run2_mutated.banks[0].bytes[3] ^= 0x80;
        assert!(matches!(
            verify_two_run_boot_capture(&run1, &run2_mutated),
            Err(BootCaptureError::NonDeterministicCapture { .. })
        ));

        // (d) Admitting the verified receipt into `FactDb` (via content-free
        //     `EvaluatedImageReceiptV1`) closes `0x8020_0000` with 0 unsupported
        //     destinations and packs/materializes under `BLOCK_PACK_SCHEMA_V3`.
        let mut enriched_facts = baseline_facts;
        let evaluated_receipts =
            admit_boot_capture_receipt(&rom, &mut enriched_facts, &receipt).unwrap();
        assert_eq!(evaluated_receipts.len(), 1);
        let facts_json = serde_json::to_string(&enriched_facts).unwrap();
        assert!(
            !facts_json.contains("2402002a"),
            "FactDb must remain content-free (no raw captured instruction bytes)"
        );

        let composed = compose_materialized_banks_validated_v2_with_limits(
            &rom,
            &enriched_facts,
            &[
                MaterializedBankInput {
                    bank: BOOT_BANK,
                    va_start: 0x8000_0400,
                    bytes: &rom.bytes[0x1000..0x2000],
                    seed_roots: &boot_roots,
                },
                MaterializedBankInput {
                    bank: &captured.bank,
                    va_start: captured.va_start,
                    bytes: &captured.bytes,
                    seed_roots: &captured.seed_roots,
                },
            ],
            MultiBankCompositionLimits::default(),
        )
        .unwrap();
        let final_board = scoreboard(composed.snapshots());
        assert_eq!(final_board.unsupported, 0);

        let boot_pack = emit_validated_block_pack_v2(&composed, 0, &rom).unwrap();
        let captured_pack = emit_validated_block_pack_v2(&composed, 1, &rom).unwrap();
        let mat_boot =
            materialize_block_pack_with_facts(&boot_pack, &rom, Some(&enriched_facts)).unwrap();
        let mat_captured =
            materialize_block_pack_with_facts(&captured_pack, &rom, Some(&enriched_facts))
                .unwrap();
        assert_eq!(mat_boot.len(), 1);
        assert_eq!(mat_captured.len(), 1);
        let captured_words: Vec<u32> = mat_captured[0]
            .blocks
            .iter()
            .flat_map(|b| b.words.iter().copied())
            .collect();
        assert_eq!(
            captured_words,
            vec![
                0x2402_002a,
                0x1040_0002,
                0x0000_0000,
                0x2442_0001,
                0x03e0_0008,
                0x0000_0000,
            ]
        );
    }

    #[test]
    fn tlbwi_mapped_kuseg_code_and_pi_dma_are_captured_deterministically() {
        // Boot stub uses synchronous PI DMA (`0xa460_0000..0xa460_000c`) to DMA
        // 16 bytes from ROM `0x2000` into physical RDRAM `0x0030_0000`, maps
        // `KUSEG 0x7000_0000 -> physical 0x0030_0000` via `tlbwi`, and jumps to
        // `0x7000_0000`.
        let kuseg_routine: [u32; 4] = [
            0x2402_0077, // addiu $v0, $zero, 0x77
            0x2442_0003, // addiu $v0, $v0, 3
            0x03e0_0008, // jr $ra
            0x0000_0000, // nop
        ];
        // EntryLo0 for physical 0x0030_0000 (PFN = 0x300, shifted << 6 = 0x0000_c000, | D|V|G = 0x7):
        let entry_lo0: u32 = ((0x0030_0000 >> 6) & 0x03ff_ffc0) | 0x7;
        let entry_lo1: u32 = 0x1; // Global=1, Valid=0 for odd 4 KiB page

        let boot_words: [u32; 21] = [
            0x3c08_a460, // lui   $t0, 0xa460
            0x3c09_0030, // lui   $t1, 0x0030       (DRAM phys = 0x0030_0000)
            0xad09_0000, // sw    $t1, 0($t0)       (PI_DRAM_ADDR)
            0x3c0a_1000, // lui   $t2, 0x1000
            0x354a_2000, // ori   $t2, $t2, 0x2000  (CART phys = 0x1000_2000)
            0xad0a_0004, // sw    $t2, 4($t0)       (PI_CART_ADDR)
            0x240b_000f, // addiu $t3, $zero, 15    (len - 1 = 15 -> 16 bytes)
            0xad0b_000c, // sw    $t3, 12($t0)      (PI_WR_LEN)
            // Configure TLB index 0 for 4 KiB page at 0x7000_0000 -> PA 0x0030_0000:
            0x4080_0000, // mtc0  $zero, Index ($0)
            0x4080_2800, // mtc0  $zero, PageMask ($5)
            0x3c0c_7000, // lui   $t4, 0x7000
            0x408c_5000, // mtc0  $t4, EntryHi ($10)
            0x3c0d_0000 | (entry_lo0 >> 16),
            0x35ad_0000 | (entry_lo0 & 0xffff),
            0x408d_1000, // mtc0  $t5, EntryLo0 ($2)
            0x240e_0000 | entry_lo1,
            0x408e_1800, // mtc0  $t6, EntryLo1 ($3)
            0x4200_0002, // tlbwi
            0x3c0f_7000, // lui   $t7, 0x7000
            0x01e0_0008, // jr    $t7
            0x0000_0000, // nop
        ];

        let mut raw = vec![0u8; 0x3000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, 0x8000_0400);
        for (i, &w) in boot_words.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + i * 4, w);
        }
        for (i, &w) in kuseg_routine.iter().enumerate() {
            put_u32(&mut raw, 0x2000 + i * 4, w);
        }
        let rom = normalize(&raw).unwrap();

        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(1_024),
        )
        .unwrap();
        assert_eq!(receipt.banks.len(), 1);
        assert_eq!(receipt.banks[0].bank, "boot_capture_70000000");
        assert_eq!(receipt.banks[0].va_start, 0x7000_0000);
        assert_eq!(receipt.banks[0].va_end, 0x7000_0010);
        assert_eq!(receipt.banks[0].physical_start, 0x0030_0000);
        assert_eq!(receipt.banks[0].seed_roots, vec![0x7000_0000]);
    }

    #[test]
    fn validator_rejects_malformed_bank_geometries_and_reserved_names() {
        let (rom, payload) = synthetic_compressed_loader_rom();
        let good_bank = BootCaptureBankV1 {
            bank: "boot_capture_80200000".to_owned(),
            va_start: 0x8020_0000,
            va_end: 0x8020_0000 + payload.len() as u32,
            physical_start: 0x0020_0000,
            bytes_sha256: sha256_hex(&payload),
            bytes: payload.clone(),
            seed_roots: vec![0x8020_0000],
            generation: 0,
        };
        let make_run = |banks: Vec<BootCaptureBankV1>| BootCaptureRunSnapshotV1 {
            normalized_rom_sha256: rom.sha256.clone(),
            instruction_budget: 1_024,
            retired_instructions: 100,
            rsp_launch_policy: RspLaunchPolicyV1::StopAtFirstLaunch,
            rsp_modeled_tasks: 0,
            input_schedule: BootInputScheduleV1::Neutral,
            vi_cadence: BootCaptureViCadenceV2::Legacy33600,
            superseded_banks: 0,
            banks,
        };

        // Reserved "boot" bank name rejected.
        let mut reserved = good_bank.clone();
        reserved.bank = "boot".to_owned();
        let run_reserved = make_run(vec![reserved]);
        assert_eq!(
            verify_two_run_boot_capture(&run_reserved, &run_reserved),
            Err(BootCaptureError::ReservedBootBankName)
        );

        // Out-of-RDRAM physical span rejected.
        let mut out_of_rdram = good_bank.clone();
        out_of_rdram.physical_start = MAX_BOOT_CAPTURE_RDRAM_BYTES;
        let run_oob = make_run(vec![out_of_rdram]);
        assert!(matches!(
            verify_two_run_boot_capture(&run_oob, &run_oob),
            Err(BootCaptureError::OutOfRdramPhysicalSpan { .. })
        ));

        // Empty seed_roots rejected.
        let mut no_roots = good_bank.clone();
        no_roots.seed_roots.clear();
        let run_no_roots = make_run(vec![no_roots]);
        assert!(matches!(
            verify_two_run_boot_capture(&run_no_roots, &run_no_roots),
            Err(BootCaptureError::EmptySeedRoots { .. })
        ));

        // Overlapping physical spans rejected.
        let mut second = good_bank.clone();
        second.bank = "boot_capture_80300000".to_owned();
        second.va_start = 0x8030_0000;
        second.va_end = 0x8030_0000 + payload.len() as u32;
        second.physical_start = 0x0020_0004;
        second.seed_roots = vec![0x8030_0000];
        let run_overlap = make_run(vec![good_bank.clone(), second]);
        assert!(matches!(
            verify_two_run_boot_capture(&run_overlap, &run_overlap),
            Err(BootCaptureError::OverlappingPhysicalSpans { .. })
        ));

        // Receipt validation checks deterministic_runs >= 2 and ROM SHA-256.
        let mut receipt =
            verify_two_run_boot_capture(&make_run(vec![good_bank]), &make_run(vec![
                BootCaptureBankV1 {
                    bank: "boot_capture_80200000".to_owned(),
                    va_start: 0x8020_0000,
                    va_end: 0x8020_0000 + payload.len() as u32,
                    physical_start: 0x0020_0000,
                    bytes_sha256: sha256_hex(&payload),
                    bytes: payload,
                    seed_roots: vec![0x8020_0000],
                    generation: 0,
                },
            ]))
            .unwrap();
        receipt.deterministic_runs = 1;
        assert_eq!(
            validate_boot_capture_receipt(&receipt, &rom),
            Err(BootCaptureError::InsufficientDeterministicRuns { actual: 1 })
        );
    }

    #[test]
    fn si_eeprom_probe_releases_a_waiting_loader() {
        // Boot cannot reach the PI DMA if SI just echoes the request's 0x03.
        let mut raw = vec![0u8; 0x112000];
        put_u32(&mut raw, 0, 0x8037_1240);
        put_u32(&mut raw, 8, 0x8000_0400);
        // Four channel skips, dummy, EEPROM status query, terminator.
        raw[0x1204..0x120d].copy_from_slice(&[0xff, 1, 3, 0, 0xff, 0xff, 0xff, 0xff, 0xfe]);
        raw[0x123f] = 1;
        let boot = [
            0x3c08_a480, // SI registers
            0x3409_0600, // frame at boot + 0x200
            0xad09_0000,
            0x340a_07c0,
            0xad0a_0010, // DRAM -> PIF
            0xad0a_0004, // PIF -> DRAM
            0x3c0b_8000,
            0x916c_0606, // lbu t4, 0x606(t3)
            0x340d_0083, // rx length 3 | no response
            0x158d_ffff, // bne t4, t5, wait
            0x0000_0000,
            0x3c08_a460, // PI registers
            0x3c09_0020,
            0xad09_0000,
            0x3c09_1011,
            0xad09_0004,
            0x2409_000f,
            0xad09_000c, // 16 bytes to 0x8020_0000
            0x0808_0000, // j 0x8020_0000
            0x0000_0000,
        ];
        for (i, word) in boot.into_iter().enumerate() {
            put_u32(&mut raw, 0x1000 + i * 4, word);
        }
        put_u32(&mut raw, 0x110000, 0x2402_002a);
        put_u32(&mut raw, 0x110004, 0x03e0_0008);
        let rom = normalize(&raw).unwrap();
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(2048),
        )
        .unwrap();
        assert_eq!(receipt.banks.len(), 1);
        assert_eq!(receipt.banks[0].seed_roots, [0x8020_0000]);
    }

    #[test]
    fn bare_metal_pif_si_dma_and_mi_pi_interrupt_vector_capture_deterministically() {
        // Synthetic ROM that exercises:
        // 1. PIF RAM lockout termination write (`*(u32*)0xBFC0_07FC = 8`).
        // 2. Synchronous 64-byte SI DMA round-trip (`0xa480_0000` + `0xa480_0004`
        //    PIF->RDRAM) verifying zero RefCell re-entrancy when the write observer
        //    fires.
        // 3. Installs a minimal VR4300 exception handler at `0x8000_0180` that
        //    clears `MI_INTR_PI` via `PI_STATUS` (`0xa460_0010 = 2`), sets a flag
        //    word in RDRAM, and returns via `eret`.
        // 4. Enables `MI_INTR_PI` + `COP0 Status (IE | IM2)`, triggers a PI DMA
        //    loading a 4-word payload into `0x8020_0000`, polls the IRQ flag set
        //    by `0x8000_0180`, and calls `0x8020_0000`.
        const ERET: u32 = 0x4200_0018;
        let payload_words = [
            0x2402_002au32, // addiu $v0, $zero, 42
            0x03e0_0008u32, // jr $ra
            0x0000_0000u32, // nop
            0x0000_0000u32, // nop
        ];
        let payload_rom_off = 0x0011_0000usize;
        let mut raw = vec![0u8; payload_rom_off + 0x1000];
        raw[0..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        raw[8..12].copy_from_slice(&0x8000_0400u32.to_be_bytes());
        for (i, &w) in payload_words.iter().enumerate() {
            let off = payload_rom_off + i * 4;
            raw[off..off + 4].copy_from_slice(&w.to_be_bytes());
        }

        let mut boot = Vec::<u32>::new();
        // 1. Write PIF lockout register 0xBFC0_07FC = 8
        boot.push(0x3c08_bfc0); // lui $t0, 0xbfc0
        boot.push(0x2409_0008); // addiu $t1, $zero, 8
        boot.push(0xad09_07fc); // sw $t1, 0x07fc($t0)
        // 2. SI DMA: 64 bytes from PIF RAM to RDRAM 0x0030_0000
        boot.push(0x3c08_a480); // lui $t0, 0xa480
        boot.push(0x3c09_0030); // lui $t1, 0x0030
        boot.push(0xad09_0000); // sw $t1, 0x0000($t0) (SI_DRAM_ADDR)
        boot.push(0x340a_07c0); // ori $t2, $zero, 0x07c0
        boot.push(0xad0a_0004); // sw $t2, 0x0004($t0) (SI_PIF_ADDR_RD64B)
        boot.push(0xad00_0018); // sw $zero, 0x0018($t0) (clear MI_INTR_SI)
        // 3. Install 4-word IRQ handler at 0x8000_0180:
        //    lui $k0, 0xa460; ori $k1, $zero, 2; sw $k1, 0x0010($k0);
        //    lui $k0, 0x8030; ori $k1, $zero, 1; sw $k1, 0x0100($k0); eret
        let handler_words = [
            0x3c1a_a460u32,
            0x341b_0002u32,
            0xaf5b_0010u32,
            0x3c1a_8030u32,
            0x341b_0001u32,
            0xaf5b_0100u32,
            ERET,
        ];
        boot.push(0x3c08_8000); // lui $t0, 0x8000
        for (i, &hw) in handler_words.iter().enumerate() {
            boot.push(0x3c09_0000 | (hw >> 16)); // lui $t1, hi
            boot.push(0x3529_0000 | (hw & 0xffff)); // ori $t1, $t1, lo
            boot.push(0xad09_0000 | (0x0180 + (i as u32) * 4)); // sw $t1, 0x0180+4i($t0)
        }
        // 4. Enable MI_INTR_PI mask (bit 9 = 0x200) and COP0 Status IE | IM2 (0x3400_0401)
        boot.push(0x3c08_a430); // lui $t0, 0xa430
        boot.push(0x3409_0200); // ori $t1, $zero, 0x0200 (SET_PI_MASK)
        boot.push(0xad09_000c); // sw $t1, 0x000c($t0) (MI_INTR_MASK)
        boot.push(0x3c08_3400); // lui $t0, 0x3400
        boot.push(0x3508_0401); // ori $t0, $t0, 0x0401
        boot.push(0x4088_6000); // mtc0 $t0, $12 (Status)
        // 5. Trigger PI DMA: cart 0x1011_0000 -> RDRAM 0x0020_0000, 16 bytes
        boot.push(0x3c08_a460); // lui $t0, 0xa460
        boot.push(0x3c09_0020); // lui $t1, 0x0020
        boot.push(0xad09_0000); // sw $t1, 0x0000($t0) (PI_DRAM_ADDR)
        boot.push(0x3c09_1011); // lui $t1, 0x1011
        boot.push(0xad09_0004); // sw $t1, 0x0004($t0) (PI_CART_ADDR)
        boot.push(0x2409_000f); // addiu $t1, $zero, 15 (16 bytes)
        boot.push(0xad09_000c); // sw $t1, 0x000c($t0) (PI_WR_LEN)
        // 6. Wait for handler flag *(u32*)0x8030_0100 != 0
        boot.push(0x3c08_8030); // lui $t0, 0x8030
        boot.push(0x8d09_0100); // lw $t1, 0x0100($t0)
        boot.push(0x1120_fffe); // beq $t1, $zero, -2 (loop)
        boot.push(0x0000_0000); // nop
        // 7. Call loaded payload at 0x8020_0000 and return via sentinel $ra
        boot.push(0x0c08_0000); // jal 0x8020_0000
        boot.push(0x0000_0000); // nop
        boot.push(0x03e0_0008); // jr $ra
        boot.push(0x0000_0000); // nop

        for (i, &w) in boot.iter().enumerate() {
            let off = 0x1000 + i * 4;
            raw[off..off + 4].copy_from_slice(&w.to_be_bytes());
        }

        let rom = normalize(&raw).expect("normalize synthetic IRQ ROM");
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(20_000),
        )
        .expect("deterministic 2-run capture across PIF, SI DMA, and MI_INTR_PI IRQ");
        assert_eq!(receipt.deterministic_runs, 2);
        assert_eq!(receipt.banks.len(), 1);
        assert_eq!(receipt.banks[0].bank, "boot_capture_80200000");
        assert_eq!(receipt.banks[0].va_start, 0x8020_0000);
        assert_eq!(receipt.banks[0].seed_roots, vec![0x8020_0000]);
    }

    #[test]
    fn admit_rejects_tampered_va_roots_or_retirement_without_mutating_facts() {
        let (rom, _payload) = synthetic_compressed_loader_rom();
        let valid = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(2048),
        )
        .expect("capture synthetic compressed ROM");

        // 1. Shift VA from 0x8020_0000 to 0x8030_0000 while keeping physical/bytes/SHA identical.
        let mut shifted_va = valid.clone();
        shifted_va.banks[0].bank = "boot_capture_80300000".to_owned();
        shifted_va.banks[0].va_start = 0x8030_0000;
        shifted_va.banks[0].va_end = 0x8030_0000 + shifted_va.banks[0].bytes.len() as u32;
        shifted_va.banks[0].seed_roots = vec![0x8030_0000];
        let mut facts = FactDb::new();
        assert!(matches!(
            admit_boot_capture_receipt(&rom, &mut facts, &shifted_va),
            Err(BootCaptureError::RederivationMismatch { .. })
        ));
        assert!(facts.proven_bank_images().is_empty());

        // 2. Fabricate an extra aligned interior root.
        let mut extra_root = valid.clone();
        extra_root.banks[0].seed_roots.push(0x8020_0004);
        assert!(matches!(
            admit_boot_capture_receipt(&rom, &mut facts, &extra_root),
            Err(BootCaptureError::RederivationMismatch { .. })
        ));
        assert!(facts.proven_bank_images().is_empty());

        // 3. Fabricate retired_instructions count.
        let mut bad_retired = valid.clone();
        bad_retired.retired_instructions = bad_retired.retired_instructions.saturating_sub(1);
        assert!(matches!(
            admit_boot_capture_receipt(&rom, &mut facts, &bad_retired),
            Err(BootCaptureError::RederivationMismatch { .. })
        ));
        assert!(facts.proven_bank_images().is_empty());
    }

    #[test]
    fn rejects_executing_unwritten_non_boot_rdram() {
        let mut raw = vec![0u8; 0x2000];
        raw[0..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        raw[8..12].copy_from_slice(&0x8000_0400u32.to_be_bytes());
        // Boot stub jumps straight into untouched zero-filled RDRAM 0x8020_0000.
        put_u32(&mut raw, 0x1000, 0x0808_0000); // j 0x8020_0000
        put_u32(&mut raw, 0x1004, 0x0000_0000); // nop
        let rom = normalize(&raw).unwrap();
        let err = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(256),
        )
        .unwrap_err();
        assert_eq!(
            err,
            BootCaptureError::ExecutedUnwrittenRdram {
                pc: 0x8020_0000,
                physical_address: 0x0020_0000,
            }
        );
    }

    #[test]
    fn rejects_first_entry_self_overwriting_instruction() {
        let mut raw = vec![0u8; 0x2000];
        raw[0..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        raw[8..12].copy_from_slice(&0x8000_0400u32.to_be_bytes());
        // Write a 3-word self-zeroing payload at 0x8020_0000:
        //   0x8020_0000: sw $zero, 0($t0)   (overwrites itself on first execution!)
        //   0x8020_0004: jr $ra
        //   0x8020_0008: nop
        let boot = [
            0x3c08_8020u32, // lui $t0, 0x8020
            0x3c09_ad00u32, // lui $t1, 0xad00
            0x3529_0000u32, // ori $t1, $t1, 0x0000 (sw $zero, 0($t0))
            0xad09_0000u32, // sw $t1, 0($t0)
            0x3c09_03e0u32, // lui $t1, 0x03e0
            0x3529_0008u32, // ori $t1, $t1, 0x0008 (jr $ra)
            0xad09_0004u32, // sw $t1, 4($t0)
            0xad00_0008u32, // sw $zero, 8($t0) (nop)
            0x0c08_0000u32, // jal 0x8020_0000
            0x0000_0000u32, // nop
            0x03e0_0008u32, // jr $ra
            0x0000_0000u32, // nop
        ];
        for (i, &w) in boot.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + i * 4, w);
        }
        let rom = normalize(&raw).unwrap();
        let err = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(256),
        )
        .unwrap_err();
        assert_eq!(
            err,
            BootCaptureError::CapturedCodeOverwrittenDuringBoot {
                physical_address: 0x0020_0000,
            }
        );
    }

    #[test]
    fn tlb_projection_splits_around_unmapped_interior_page() {
        // DMA 3 contiguous 4 KiB pages from ROM 0x11_0000 -> RDRAM 0x0020_0000..0x0020_3000.
        // Map ONLY page 0 (0x0010_0000 -> 0x0020_0000, odd page invalid) and page 2
        // (0x0010_2000 -> 0x0020_2000, odd page invalid) via `tlbwi`, leaving middle
        // page 1 (0x0010_1000 / physical 0x0020_1000) unmapped.
        let rom_off = 0x0011_0000usize;
        let mut raw = vec![0u8; rom_off + 0x4000];
        raw[0..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        raw[8..12].copy_from_slice(&0x8000_0400u32.to_be_bytes());
        // Page 0 (0x0010_0000): `j 0x0010_2000; nop`
        put_u32(&mut raw, rom_off, 0x0804_0800); // j 0x0010_2000
        put_u32(&mut raw, rom_off + 4, 0x0000_0000);
        // Page 2 (0x0010_2000): `addiu $v0, $zero, 9; jr $ra; nop`
        put_u32(&mut raw, rom_off + 0x2000, 0x2402_0009);
        put_u32(&mut raw, rom_off + 0x2004, 0x03e0_0008);
        put_u32(&mut raw, rom_off + 0x2008, 0x0000_0000);

        let boot = [
            // PI DMA 3 pages (0x3000 bytes) from cart 0x1011_0000 -> RDRAM 0x0020_0000
            0x3c08_a460u32, // lui $t0, 0xa460
            0x3c09_0020u32, // lui $t1, 0x0020
            0xad09_0000u32, // sw $t1, 0($t0)
            0x3c09_1011u32, // lui $t1, 0x1011
            0xad09_0004u32, // sw $t1, 4($t0)
            0x3409_2fffu32, // ori $t1, $zero, 0x2fff (0x3000 bytes)
            0xad09_000cu32, // sw $t1, 0xc($t0)
            // TLB entry 0: 4 KiB pages, VA 0x0010_0000 -> PA 0x0020_0000 (even valid, odd invalid)
            0x4080_2800u32, // mtc0 $zero, PageMask ($5) = 0 (4 KiB)
            0x4080_0000u32, // mtc0 $zero, Index ($0) = 0
            0x3c08_0010u32, // lui $t0, 0x0010
            0x4088_5000u32, // mtc0 $t0, EntryHi ($10)
            // EntryLo0 = ((0x0020_0000 >> 12) << 6) | 0x17 = (0x200 << 6) | 0x17 = 0x8017
            0x3408_8017u32, // ori $t0, $zero, 0x8017
            0x4088_1000u32, // mtc0 $t0, EntryLo0 ($2)
            0x4080_1800u32, // mtc0 $zero, EntryLo1 ($3) = invalid (V=0)
            0x4200_0002u32, // tlbwi
            // TLB entry 1: VA 0x0010_2000 -> PA 0x0020_2000 (even valid, odd invalid)
            0x2408_0001u32, // addiu $t0, $zero, 1
            0x4088_0000u32, // mtc0 $t0, Index ($0) = 1
            0x3c08_0010u32,
            0x3508_2000u32, // $t0 = 0x0010_2000
            0x4088_5000u32, // mtc0 $t0, EntryHi ($10)
            // EntryLo0 = ((0x0020_2000 >> 12) << 6) | 0x17 = (0x202 << 6) | 0x17 = 0x8097
            0x3408_8097u32,
            0x4088_1000u32, // mtc0 $t0, EntryLo0 ($2)
            0x4080_1800u32, // mtc0 $zero, EntryLo1 ($3) = invalid (V=0)
            0x4200_0002u32, // tlbwi
            // Call 0x0010_0000 via `jalr` (KSEG0 `jal` keeps top nibble 0x8) -> jumps to 0x0010_2000 -> returns
            0x3c19_0010u32, // lui $t9, 0x0010
            0x0320_f809u32, // jalr $ra, $t9
            0x0000_0000u32, // nop
            0x03e0_0008u32, // jr $ra
            0x0000_0000u32, // nop
        ];
        for (i, &w) in boot.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + i * 4, w);
        }
        let rom = normalize(&raw).unwrap();
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(2048),
        )
        .expect("capture split mapped TLB pages");
        assert_eq!(receipt.banks.len(), 2, "must split around unmapped middle page");
        assert_eq!(receipt.banks[0].bank, "boot_capture_00100000");
        assert_eq!(receipt.banks[0].va_start, 0x0010_0000);
        assert_eq!(receipt.banks[0].va_end, 0x0010_1000);
        assert_eq!(receipt.banks[0].physical_start, 0x0020_0000);
        assert_eq!(receipt.banks[1].bank, "boot_capture_00102000");
        assert_eq!(receipt.banks[1].va_start, 0x0010_2000);
        assert_eq!(receipt.banks[1].va_end, 0x0010_3000);
        assert_eq!(receipt.banks[1].physical_start, 0x0020_2000);
    }

    #[test]
    fn architectural_tlb_fetch_fault_routes_to_guest_refill_handler() {
        const ERET: u32 = 0x4200_0018;
        let rom_off = 0x0011_0000usize;
        let mut raw = vec![0u8; rom_off + 0x2000];
        raw[0..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        raw[8..12].copy_from_slice(&0x8000_0400u32.to_be_bytes());
        // TLB refill handler at 0x8000_0000 starting with a legal MIPS `NOP`
        // (proving vector installation is tracked by writes, not non-zero opcode),
        // installing VA 0x0010_0000 -> PA 0x0020_0000 (ASID 0, G=0) and `eret`.
        let refill_handler = [
            0x0000_0000u32, // nop (legal first instruction!)
            0x4080_2800u32, // mtc0 $zero, PageMask
            0x341a_8016u32, // ori $k0, $zero, 0x8016 (PA 0x20_0000, V=1, D=1, G=0)
            0x409a_1000u32, // mtc0 $k0, EntryLo0
            0x4080_1800u32, // mtc0 $zero, EntryLo1
            0x4200_0006u32, // tlbwr
            ERET,
        ];
        // Make `jr $ra` (whose delay slot sets EntryHi.ASID = 1, invalidating the
        // G=0/ASID=0 mapping before post-execution translation) the VERY FIRST
        // instruction of the mapped payload at 0x0010_0000 so no earlier
        // instruction anchors the page — proving pre-execution translation state
        // is preserved.
        put_u32(&mut raw, rom_off, 0x03e0_0008); // jr $ra
        put_u32(&mut raw, rom_off + 4, 0x408a_5000); // mtc0 $t2, EntryHi ($10) (delay slot: ASID=1!)
        put_u32(&mut raw, rom_off + 8, 0x0000_0000);
        let mut boot = Vec::<u32>::new();
        // Copy refill handler to 0x8000_0000
        boot.push(0x3c08_8000);
        for (i, &hw) in refill_handler.iter().enumerate() {
            boot.push(0x3c09_0000 | (hw >> 16));
            boot.push(0x3529_0000 | (hw & 0xffff));
            boot.push(0xad09_0000 | ((i as u32) * 4));
        }
        // PI DMA 1 page -> RDRAM 0x0020_0000
        boot.extend_from_slice(&[
            0x3c08_a460,
            0x3c09_0020,
            0xad09_0000,
            0x3c09_1011,
            0xad09_0004,
            0x3409_0fff,
            0xad09_000c,
            // Initialize $t2 = 1 before jumping so `jr $ra; mtc0 $t2, EntryHi` is
            // the first and only unit executed on the newly mapped page.
            0x240a_0001, // addiu $t2, $zero, 1
            // Jump into unmapped KUSEG 0x0010_0000 via `jalr` -> triggers TLB refill fetch fault -> 0x8000_0000!
            0x3c19_0010, // lui $t9, 0x0010
            0x0320_f809, // jalr $ra, $t9
            0x0000_0000, // nop
            0x03e0_0008, // jr $ra
            0x0000_0000, // nop
        ]);
        for (i, &w) in boot.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + i * 4, w);
        }
        let rom = normalize(&raw).unwrap();
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(2048),
        )
        .expect("TLB refill fetch fault must route to guest handler at 0x8000_0000");
        assert_eq!(receipt.banks.len(), 1);
        assert_eq!(receipt.banks[0].bank, "boot_capture_00100000");
        assert_eq!(receipt.banks[0].va_start, 0x0010_0000);
        assert_eq!(receipt.banks[0].va_end, 0x0010_1000);
        assert_eq!(receipt.banks[0].physical_start, 0x0020_0000);
    }

    #[test]
    fn cop0_count_runs_half_rate_and_latches_ip7_on_compare_zero_wrap() {
        const ERET: u32 = 0x4200_0018;
        let mut raw = vec![0u8; 0x2000];
        raw[0..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        raw[8..12].copy_from_slice(&0x8000_0400u32.to_be_bytes());
        // Handler at 0x8000_0180: clear IP7 via `mtc0 $k0, Compare` (= 0x1234), set *(0x8030_0000) = 1, eret.
        let handler = [
            0x341a_1234u32, // ori $k0, $zero, 0x1234
            0x409a_5800u32, // mtc0 $k0, Compare ($11)
            0x3c1a_8030u32, // lui $k0, 0x8030
            0x341b_0001u32, // ori $k1, $zero, 1
            0xaf5b_0000u32, // sw $k1, 0($k0)
            ERET,
        ];
        let mut boot = Vec::<u32>::new();
        // Install handler at 0x8000_0180
        boot.push(0x3c08_8000);
        for (i, &hw) in handler.iter().enumerate() {
            boot.push(0x3c09_0000 | (hw >> 16));
            boot.push(0x3529_0000 | (hw & 0xffff));
            boot.push(0xad09_0000 | (0x0180 + (i as u32) * 4));
        }
        // Write 2-word payload at 0x8020_0000: `jr $ra; nop`
        boot.extend_from_slice(&[
            0x3c08_8020,
            0x3c09_03e0,
            0x3529_0008,
            0xad09_0000,
            0xad00_0004,
            // Compare = 0, Count = 0xFFFF_FFFE, Status = CU0|CU1|FR|IM7|IE (0x3400_8001).
            // Per `fn64-abi/src/recompiled/runners.rs`, `mtc0 Count` commits phase=0
            // BEFORE charging its own 1 instruction (`phase -> 1`); one subsequent
            // instruction (`mfc0 $s0, Count`) retires with total=2 -> Count advances
            // to 0xFFFF_FFFF, and one more `mfc0` after 1 NOP sees 0xFFFF_FFFF
            // (verifying exact half-rate Count-write phase alignment!).
            0x4080_5800, // mtc0 $zero, Compare ($11) = 0
            0x2408_fffe, // addiu $t0, $zero, -2 (0xFFFF_FFFE)
            0x4088_4800, // mtc0 $t0, Count ($9) -> committed then +1 instr (phase=1, Count=0xFFFF_FFFE)
            0x4010_4800, // mfc0 $s0, Count ($9) -> reads 0xFFFF_FFFE, retires +1 instr (phase=0, Count=0xFFFF_FFFF)
            0x4011_4800, // mfc0 $s1, Count ($9) -> reads 0xFFFF_FFFF!
            // Verify $s0 == 0xFFFF_FFFE and $s1 == 0xFFFF_FFFF; trap via unsupported MMIO if phase diverged!
            0x1608_0005, // bne $s0, $t0, +5 (mismatch -> fault at i+6)
            0x2409_ffff, // addiu $t1, $zero, -1 (0xFFFF_FFFF) (delay)
            0x1629_0003, // bne $s1, $t1, +3 (mismatch -> fault at i+6)
            0x0000_0000, // nop
            0x1000_0003, // beq $zero, $zero, +3 (phase matched -> i+8)
            0x0000_0000, // nop
            0x3c08_a460, // lui $t0, 0xa460 (fault path at i+6)
            0xad00_0008, // sw $zero, PI_RD_LEN($t0) -> loud fault on phase mismatch!
            0x3c08_3400,
            0x3508_8001, // Status: IE | IM7
            0x4088_6000, // mtc0 $t0, Status ($12)
            // Poll flag *(0x8030_0000) != 0 (fires once half-rate Count wraps through 0!)
            0x3c08_8030,
            0x8d09_0000, // lw $t1, 0($t0)
            0x1120_fffe, // beq $t1, $zero, -2
            0x0000_0000, // nop
            // Call 0x8020_0000 and return
            0x0c08_0000, // jal 0x8020_0000
            0x0000_0000, // nop
            0x03e0_0008, // jr $ra
            0x0000_0000, // nop
        ]);
        for (i, &w) in boot.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + i * 4, w);
        }
        let rom = normalize(&raw).unwrap();
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(512),
        )
        .expect("half-rate Count wrap through Compare == 0 must latch IP7");
        assert_eq!(receipt.banks.len(), 1);
        assert_eq!(receipt.banks[0].bank, "boot_capture_80200000");
    }

    #[test]
    fn unsupported_mmio_sp_dma_and_pi_rd_len_fault_loudly() {
        for (hi, lo, val) in [
            (0xa404u16, 0x0008u16, 0x000fu32), // SP_RD_LEN_REG
            (0xa404u16, 0x0010u16, 0x0001u32), // SP_STATUS_REG clear HALT
            (0xa460u16, 0x0008u16, 0x000fu32), // PI_RD_LEN_REG
            (0xa410u16, 0x0000u16, 0x0000u32), // DPC_START_REG
        ] {
            let mut raw = vec![0u8; 0x2000];
            raw[0..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
            raw[8..12].copy_from_slice(&0x8000_0400u32.to_be_bytes());
            put_u32(&mut raw, 0x1000, 0x3c08_0000 | u32::from(hi)); // lui $t0, hi
            put_u32(&mut raw, 0x1004, 0x3409_0000 | (val & 0xffff)); // ori $t1, $zero, val
            put_u32(&mut raw, 0x1008, 0xad09_0000 | u32::from(lo)); // sw $t1, lo($t0)
            put_u32(&mut raw, 0x100c, 0x03e0_0008); // jr $ra
            put_u32(&mut raw, 0x1010, 0x0000_0000);
            let rom = normalize(&raw).unwrap();
            let err = run_deterministic_boot_capture(
                &rom,
                BootCaptureConfigV1::stop_at_first_launch(128),
            )
            .unwrap_err();
            assert!(
                matches!(err, BootCaptureError::ExecutionFault { .. }),
                "unsupported MMIO {hi:#x}:{lo:#x} must fault loudly, got {err:?}"
            );
        }
    }

    #[test]
    fn bare_metal_mmio_sp_pc_sp_mem_open_bus_and_unpop_rdram_capture_deterministically() {
        let mut raw = vec![0u8; 0x3000];
        raw[0..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        raw[8..12].copy_from_slice(&0x8000_0400u32.to_be_bytes());

        // Payload at ROM 0x2000 -> RDRAM 0x8020_0000: returns immediately.
        put_u32(&mut raw, 0x2000, 0x2402_0077); // addiu $v0, $zero, 0x77
        put_u32(&mut raw, 0x2004, 0x03e0_0008); // jr $ra
        put_u32(&mut raw, 0x2008, 0x0000_0000); // nop

        let boot_words: &[u32] = &[
            // Write & read SP_PC_REG (0xa408_0000) -> masks to 12-bit word-aligned (0x0abc).
            0x3c08_a408, // lui   $t0, 0xa408
            0x3409_1abf, // ori   $t1, $zero, 0x1abf (unaligned low bits cleared)
            0xad09_0000, // sw    $t1, 0($t0)
            0x8d0a_0000, // lw    $t2, 0($t0)
            0x340b_0abc, // ori   $t3, $zero, 0x0abc
            0x154b_002d, // bne   $t2, $t3, +45 -> word 51 (jr $ra)
            0x0000_0000, // nop
            // Write & read SP_DMEM (0xa400_0004).
            0x3c08_a400, // lui   $t0, 0xa400
            0x3409_55aa, // ori   $t1, $zero, 0x55aa
            0xad09_0004, // sw    $t1, 4($t0)
            0x8d0a_0004, // lw    $t2, 4($t0)
            0x1549_0027, // bne   $t2, $t1, +39 -> word 51 (jr $ra)
            0x0000_0000, // nop
            // Discard writes to unpopulated RDRAM (0xa080_0000) and cart ROM (0xb000_0000).
            0x3c08_a080, // lui   $t0, 0xa080
            0xad09_0000, // sw    $t1, 0($t0)
            0x8d0a_0000, // lw    $t2, 0($t0) -> 0
            0x1540_0022, // bne   $t2, $zero, +34 -> word 51 (jr $ra)
            0x0000_0000, // nop
            // Read beyond-ROM PI_DOM1_ADDR2 (0xb080_0004 -> AD16 0x0004_0004).
            0x3c08_b080, // lui   $t0, 0xb080
            0x8d0a_0004, // lw    $t2, 4($t0)
            0x3c0b_0004, // lui   $t3, 0x0004
            0x356b_0004, // ori   $t3, $t3, 0x0004
            0x154b_001c, // bne   $t2, $t3, +28 -> word 51 (jr $ra)
            0x0000_0000, // nop
            // Direct write to cart ROM (0xb000_0000) latches without faulting or mutating ROM.
            0x3c08_b000, // lui   $t0, 0xb000
            0xad09_0000, // sw    $t1, 0($t0)
            // Read absent IS-Viewer PI_DOM1_ADDR3 (0xbff0_0508 -> AD16 0x0508_0508).
            0x3c08_bff0, // lui   $t0, 0xbff0
            0x8d0a_0508, // lw    $t2, 0x0508($t0)
            0x3c0b_0508, // lui   $t3, 0x0508
            0x356b_0508, // ori   $t3, $t3, 0x0508
            0x154b_0014, // bne   $t2, $t3, +20 -> word 51 (jr $ra)
            0x0000_0000, // nop
            // Read absent N64DD IPL (0xa600_0000 -> 0) and ASIC (0xa500_0508 -> 0x0508_0508).
            0x3c08_a600, // lui   $t0, 0xa600
            0x8d0a_0000, // lw    $t2, 0($t0)
            0x1540_0010, // bne   $t2, $zero, +16 -> word 51 (jr $ra)
            0x0000_0000, // nop
            0x3c08_a500, // lui   $t0, 0xa500
            0x8d0a_0508, // lw    $t2, 0x0508($t0)
            0x154b_000c, // bne   $t2, $t3, +12 -> word 51 (jr $ra)
            0x0000_0000, // nop
            // Copy 12-byte payload via PI DMA and execute it.
            0x3c08_a460, // lui   $t0, 0xa460
            0x3c09_0020, // lui   $t1, 0x0020
            0xad09_0000, // sw    $t1, 0x00($t0) (PI_DRAM_ADDR = 0x0020_0000)
            0x3c09_1000, // lui   $t1, 0x1000
            0x3529_2000, // ori   $t1, $t1, 0x2000
            0xad09_0004, // sw    $t1, 0x04($t0) (PI_CART_ADDR = 0x1000_2000)
            0x2409_000b, // addiu $t1, $zero, 11 (12 bytes)
            0xad09_000c, // sw    $t1, 0x0c($t0) (PI_WR_LEN)
            0x3c08_8020, // lui   $t0, 0x8020
            0x0100_0008, // jr    $t0
            0x0000_0000, // nop
            0x03e0_0008, // jr    $ra (mismatch path)
            0x0000_0000, // nop
        ];
        for (i, &w) in boot_words.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + i * 4, w);
        }

        let rom = normalize(&raw).unwrap();
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(2048),
        )
        .expect("bare-metal MMIO probe windows must capture deterministically");
        assert_eq!(receipt.banks.len(), 1);
        assert_eq!(receipt.banks[0].bank, "boot_capture_80200000");
        assert_eq!(receipt.banks[0].seed_roots, vec![0x8020_0000]);
    }

    #[test]
    fn post_unpack_rsp_task_launch_stops_capture_cleanly_and_admits() {
        let mut raw = vec![0u8; 0x3000];
        raw[0..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        raw[8..12].copy_from_slice(&0x8000_0400u32.to_be_bytes());

        // Unpacked non-boot payload at ROM 0x2000 -> RDRAM 0x8020_0000:
        // runs a real instruction, then submits an RSP DMA (SP_MEM_ADDR 0xa404_0000),
        // followed by an infinite loop that would otherwise consume the whole budget.
        let payload_words: &[u32] = &[
            0x2402_0001, // addiu $v0, $zero, 1
            0x3c08_a404, // lui   $t0, 0xa404
            0xad00_0000, // sw    $zero, 0($t0) (SP_MEM_ADDR -> boot-completion stop)
            0x1000_ffff, // b     .
            0x0000_0000, // nop
        ];
        for (i, &w) in payload_words.iter().enumerate() {
            put_u32(&mut raw, 0x2000 + i * 4, w);
        }

        let boot_words: &[u32] = &[
            0x3c08_a460, // lui   $t0, 0xa460
            0x3c09_0020, // lui   $t1, 0x0020
            0xad09_0000, // sw    $t1, 0x00($t0)
            0x3c09_1000, // lui   $t1, 0x1000
            0x3529_2000, // ori   $t1, $t1, 0x2000
            0xad09_0004, // sw    $t1, 0x04($t0)
            0x2409_0013, // addiu $t1, $zero, 19 (20 bytes)
            0xad09_000c, // sw    $t1, 0x0c($t0)
            0x3c08_8020, // lui   $t0, 0x8020
            0x0100_0008, // jr    $t0
            0x0000_0000, // nop
        ];
        for (i, &w) in boot_words.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + i * 4, w);
        }

        let rom = normalize(&raw).unwrap();
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(100_000),
        )
        .expect("post-unpack RSP task launch must stop boot capture cleanly");
        assert!(
            receipt.retired_instructions < 100,
            "expected early clean stop at RSP task launch, retired {}",
            receipt.retired_instructions
        );
        assert_eq!(receipt.banks.len(), 1);
        assert_eq!(receipt.banks[0].bank, "boot_capture_80200000");

        let mut facts = FactDb::new();
        seed_synthetic_boot_bank_facts(&mut facts);
        let admitted = admit_boot_capture_receipt(&rom, &mut facts, &receipt)
            .expect("cleanly stopped receipt must admit");
        assert_eq!(admitted.len(), 1);
    }

    /// PI DMA of the 12-byte payload at ROM `0x2000` to `0x8020_0000`.
    const PAYLOAD_DMA: [u32; 8] = [
        0x3c08_a460, // lui   $t0, 0xa460
        0x3c09_0020, // lui   $t1, 0x0020
        0xad09_0000, // sw    $t1, 0x00($t0)
        0x3c09_1000, // lui   $t1, 0x1000
        0x3529_2000, // ori   $t1, $t1, 0x2000
        0xad09_0004, // sw    $t1, 0x04($t0)
        0x2409_000b, // addiu $t1, $zero, 11
        0xad09_000c, // sw    $t1, 0x0c($t0)
    ];
    const ENTER_PAYLOAD: [u32; 3] = [
        0x3c08_8020, // lui $t0, 0x8020
        0x0100_0008, // jr  $t0
        0x0000_0000, // nop
    ];
    /// `addiu $v0, $zero, 1; jr $ra; nop`
    const RETURNING_PAYLOAD: [u32; 3] = [0x2402_0001, 0x03e0_0008, 0x0000_0000];

    /// `lui $t0, ...; lw $t<rt>, ...($t0)` of `address`.
    fn load_word_into(rt: u32, address: u32) -> [u32; 2] {
        let high = address.wrapping_add(0x8000) >> 16;
        [0x3c08_0000 | high, 0x8d00_0000 | (rt << 16) | (address & 0xffff)]
    }

    #[test]
    fn measured_post_ipl3_sp_words_read_through_every_8_kib_mirror() {
        // 6103/7103 leaves both banks all ones, then 6103 in IMEM word 0.
        let checks = [
            (0xa400_0000u32, 0xffff_ffffu32),
            (0xa400_1000, 6103),
            (0xa400_2000, 0xffff_ffff),
            (0xa403_f000, 6103),
        ];
        let mut boot = Vec::new();
        let mut branches = Vec::new();
        for (address, expected) in checks {
            boot.extend_from_slice(&load_word_into(9, address));
            boot.push(0x3c0a_0000 | (expected >> 16)); // lui $t2, hi
            boot.push(0x354a_0000 | (expected & 0xffff)); // ori $t2, $t2, lo
            branches.push(boot.len());
            boot.push(0x152a_0000); // bne $t1, $t2, fail
            boot.push(0x0000_0000);
        }
        // A store through a mirror reads back through the base window.
        boot.extend_from_slice(&[
            0x3c08_a402, // lui $t0, 0xa402
            0x240a_002a, // addiu $t2, $zero, 42
            0xad0a_0040, // sw  $t2, 0x40($t0)
        ]);
        boot.extend_from_slice(&load_word_into(9, 0xa400_0040));
        branches.push(boot.len());
        boot.push(0x152a_0000);
        boot.push(0x0000_0000);
        boot.extend_from_slice(&PAYLOAD_DMA);
        boot.extend_from_slice(&ENTER_PAYLOAD);
        let fail = boot.len();
        boot.extend_from_slice(&[0x03e0_0008, 0x0000_0000]);
        for at in branches {
            boot[at] |= u32::try_from(fail - at - 1).unwrap();
        }

        let rom = rom_with_boot_and_payload(&boot, &RETURNING_PAYLOAD);
        let run = execute_boot_capture_run_isolated(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(4_096),
            Ipl3Build::Cic6103Or7103,
            RunFills::CANONICAL,
            resolve_initial_boot_geometry(&rom).unwrap(),
        )
        .unwrap();
        assert!(!run.read.cold_sp);
        assert_eq!(run.snapshot.banks.len(), 1, "every SP read must match");
    }

    #[test]
    fn sp_reads_after_a_modeled_task_still_fail_closed() {
        for address in [0xa400_0000u32, 0xa400_2004] {
            let mut boot = rsp_task_launch_prefix(1);
            boot.extend_from_slice(&load_word_into(9, address));
            boot.extend_from_slice(&[0x03e0_0008, 0x0000_0000]);
            let err = run_deterministic_boot_capture(
                &rom_with_boot_and_payload(&boot, &[]),
                BootCaptureConfigV1::complete_modeled_tasks(1_024),
            )
            .unwrap_err();
            assert!(
                matches!(err, BootCaptureError::ExecutionFault { .. }),
                "{address:#x}: got {err:?}"
            );
        }
    }

    #[test]
    fn parallel_capture_workers_overlap_with_private_hooks_and_ordered_errors() {
        use std::sync::{mpsc, Mutex};
        use std::time::Duration;

        let (send, recv) = mpsc::sync_channel(0);
        let recv = Mutex::new(Some(recv));
        let other = Unestablished::from_mask(1).contrast_fills();
        let [first, second] = run_scoped([RunFills::CANONICAL, other], |fill| {
            assert!(set_write_observer(Some(boot_capture_write_observer)).is_none());
            let id = std::thread::current().id();
            let error = if fill == RunFills::CANONICAL {
                let receiver = recv.lock().unwrap().take().unwrap();
                let peer = receiver.recv_timeout(Duration::from_secs(5)).unwrap();
                assert_ne!(id, peer);
                "canonical"
            } else {
                send.send(id).unwrap();
                "contrast"
            };
            assert!(set_write_observer(None).is_some());
            Err::<(), _>(error)
        });
        assert_eq!(worker_result(first), Err("canonical"));
        assert_eq!(worker_result(second), Err("contrast"));
    }

    #[test]
    fn parallel_capture_contrasts_keep_the_first_refusal() {
        // Both single-axis contrasts independently change the same instruction.
        let mut boot = load_word_into(11, 0xa400_0000).to_vec();
        boot.extend_from_slice(&load_word_into(12, 0xa800_0000));
        boot.extend_from_slice(&PAYLOAD_DMA);
        boot.extend_from_slice(&[
            0x016c_5826, // xor $t3, $t3, $t4
            0x3c0c_8020, // lui $t4, 0x8020
            0xa18b_0003, // sb  $t3, 3($t4)
        ]);
        boot.extend_from_slice(&ENTER_PAYLOAD);
        let rom = rom_with_boot_and_payload(&boot, &RETURNING_PAYLOAD);
        let config = BootCaptureConfigV1::stop_at_first_launch(4_096);
        let canonical = execute_on_fresh_thread(&rom, config, RunFills::CANONICAL).unwrap();
        for axis in [1, 2] {
            let fills = Unestablished::from_mask(axis).contrast_fills();
            let contrast = execute_on_fresh_thread(&rom, config, fills).unwrap();
            assert_ne!(contrast.snapshot.banks, canonical.snapshot.banks);
        }
        let error = run_deterministic_boot_capture(&rom, config).unwrap_err();
        assert!(
            matches!(error, BootCaptureError::ColdSpDependentCapture { .. }),
            "{error:?}"
        );
    }

    #[test]
    fn parallel_capture_contrasts_rescan_before_consuming_a_pending_result() {
        // Only the save contrast reads cold SP. Discover that axis while the
        // DPC contrast is pending, then check the newly required combination.
        let mut prefix = vec![
            0x3c08_a800, // lui $t0, 0xa800
            0x9109_0000, // lbu $t1, 0($t0)
            0x340a_00ff, // ori $t2, $zero, 0xff
            0x112a_0003, // beq $t1, $t2, skip
            0x0000_5821, // move $t3, $zero
        ];
        prefix.extend_from_slice(&load_word_into(11, 0xa400_0000));
        prefix.extend_from_slice(&rsp_task_launch_prefix(1));
        prefix.extend_from_slice(&load_word_into(12, 0xa410_0000));
        prefix.extend_from_slice(&PAYLOAD_DMA);
        let config = BootCaptureConfigV1::complete_modeled_tasks(4_096);
        for patch in [false, true] {
            let mut boot = prefix.clone();
            if patch {
                boot.extend_from_slice(&[0x3c0c_8020, 0xa18b_0003]); // sb $t3 into payload
            }
            boot.extend_from_slice(&ENTER_PAYLOAD);
            let rom = rom_with_boot_and_payload(&boot, &RETURNING_PAYLOAD);
            let canonical = execute_on_fresh_thread(&rom, config, RunFills::CANONICAL).unwrap();
            assert_eq!(canonical.read, Unestablished::from_mask(0b0110));
            let save = Unestablished::from_mask(2).contrast_fills();
            let contrast = execute_on_fresh_thread(&rom, config, save).unwrap();
            assert_eq!(contrast.read, Unestablished::from_mask(0b0111));
            assert_eq!(canonical.snapshot.banks, contrast.snapshot.banks);
            let result = run_deterministic_boot_capture(&rom, config);
            if patch {
                assert!(
                    matches!(result, Err(BootCaptureError::SaveDependentCapture { .. })),
                    "{result:?}"
                );
            } else {
                assert_eq!(result.unwrap().banks, canonical.snapshot.banks);
            }
        }
    }

    #[test]
    fn unmeasured_cold_sp_read_is_admitted_only_when_banks_ignore_it() {
        // The synthetic IPL3 is unrecognized, so SP memory is unmeasured.
        let mut ignored = load_word_into(11, 0xa400_0000).to_vec();
        ignored.extend_from_slice(&PAYLOAD_DMA);
        ignored.extend_from_slice(&ENTER_PAYLOAD);
        let config = BootCaptureConfigV1::stop_at_first_launch(4_096);
        let rom = rom_with_boot_and_payload(&ignored, &RETURNING_PAYLOAD);
        let receipt = run_deterministic_boot_capture(&rom, config).unwrap();
        assert_eq!(receipt.banks.len(), 1);

        // The same load patched into the payload's immediate.
        let mut dependent = load_word_into(11, 0xa400_0000).to_vec();
        dependent.extend_from_slice(&PAYLOAD_DMA);
        dependent.extend_from_slice(&[
            0x3c0c_8020, // lui $t4, 0x8020
            0xa18b_0003, // sb  $t3, 3($t4)
        ]);
        dependent.extend_from_slice(&ENTER_PAYLOAD);
        let rom = rom_with_boot_and_payload(&dependent, &RETURNING_PAYLOAD);
        for result in [
            run_deterministic_boot_capture(&rom, config).map(|_| ()),
            execute_boot_capture_run(&rom, config).map(|_| ()),
        ] {
            assert!(
                matches!(result, Err(BootCaptureError::ColdSpDependentCapture { .. })),
                "got {result:?}"
            );
        }
    }

    #[test]
    fn pi_bus_addresses_decode_to_rom_save_or_nothing() {
        use PiBusTarget::{CartRom, Dom2Save};
        for (address, target) in [
            (0x0800_0000, Some(Dom2Save(Dom2Offset(0)))),
            (0x0801_0000, Some(Dom2Save(Dom2Offset(0x1_0000)))),
            (0x0fff_fffe, Some(Dom2Save(Dom2Offset(0x07ff_fffe)))),
            (0x1000_0000, Some(CartRom(RomOffset(0)))),
            (0x1000_2000, Some(CartRom(RomOffset(0x2000)))),
            (0xa801_0000, None),
            (0xb000_2000, None),
            (0x1fc0_0000, None),
            (0x0500_0000, None),
            (0, None),
        ] {
            assert_eq!(PiBusTarget::decode(address), target, "{address:#x}");
        }
        for (address, len, fits) in [
            (0x0fff_fff8, 8, true),
            (0x0fff_fffe, 2, true),
            (0x0fff_fffe, 4, false),
            (0x1fbf_fff8, 8, true),
            (0x1fbf_fffe, 4, false),
            (0x0800_0000, u32::MAX, false),
        ] {
            assert_eq!(
                PiBusTarget::decode_transfer(address, len).is_some(),
                fits,
                "{address:#x}+{len:#x}"
            );
        }
    }

    fn capture_boot_and_returning_payload(boot: &[u32]) -> (NormalizedRom, IsolatedRun) {
        let rom = rom_with_boot_and_payload(boot, &RETURNING_PAYLOAD);
        let run = execute_on_fresh_thread(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(4_096),
            RunFills::CANONICAL,
        )
        .unwrap();
        (rom, run)
    }

    #[test]
    fn a_save_byte_the_banks_ignore_does_not_refuse_capture() {
        let mut boot = load_word_into(11, 0xa800_0000).to_vec();
        boot.extend_from_slice(&[
            0x3c0b_a800, // lui $t3, 0xa800
            0x916c_0001, // lbu $t4, 1($t3)
        ]);
        boot.extend_from_slice(&PAYLOAD_DMA);
        boot.extend_from_slice(&ENTER_PAYLOAD);
        let (rom, run) = capture_boot_and_returning_payload(&boot);
        assert!(run.read.save);
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(4_096),
        )
        .unwrap();
        assert_eq!(receipt.banks, run.snapshot.banks);
    }

    #[test]
    fn loaded_code_that_depends_on_the_save_is_refused() {
        // A CPU load patched into the payload's immediate.
        let mut patched = PAYLOAD_DMA.to_vec();
        patched.extend_from_slice(&[
            0x3c0b_a800, // lui $t3, 0xa800
            0x916c_0000, // lbu $t4, 0($t3)
            0x3c0d_8020, // lui $t5, 0x8020
            0xa1ac_0003, // sb  $t4, 3($t5)
        ]);
        patched.extend_from_slice(&ENTER_PAYLOAD);
        // A save DMA that lands inside an untaken CFG-reachable arm of the payload
        // (valid execution in both runs, but ProvenCode depends on save bytes).
        let mut dma_into_code = vec![
            0x3c08_a460, // lui $t0, 0xa460
            0x3c09_0020, // lui $t1, 0x0020
            0xad09_0000, // sw  $t1, 0($t0)
            0x3c09_1000, // lui $t1, 0x1000
            0x3529_2000, // ori $t1, $t1, 0x2000
            0xad09_0004, // sw  $t1, 4($t0)
            0x2409_001b, // addiu $t1, $zero, 27 (28 bytes)
            0xad09_000c, // sw  $t1, 0x0c($t0)
            // Save DMA 4 bytes into untaken arm at 0x0020_0010:
            0x3c09_0020, // lui $t1, 0x0020
            0x3529_0010, // ori $t1, $t1, 0x0010
            0xad09_0000, // sw  $t1, 0($t0)
            0x3c09_0800, // lui $t1, 0x0800
            0xad09_0004, // sw  $t1, 4($t0)
            0x2409_0003, // addiu $t1, $zero, 3 (4 bytes)
            0xad09_000c, // sw  $t1, 0x0c($t0) (PI_WR_LEN)
            0x0000_2025, // move $a0, $zero
        ];
        dma_into_code.extend_from_slice(&ENTER_PAYLOAD);
        let branching_payload = [
            0x1480_0003, // 0x00: bne   $a0, $zero, +3 (0x10)
            0x0000_0000, // 0x04: nop
            0x03e0_0008, // 0x08: jr    $ra
            0x0000_0000, // 0x0c: nop
            0x2402_0001, // 0x10: untaken arm overwritten by save DMA
            0x03e0_0008, // 0x14: jr    $ra
            0x0000_0000, // 0x18: nop
        ];
        let config = BootCaptureConfigV1::stop_at_first_launch(4_096);
        for (boot, payload) in [
            (patched, RETURNING_PAYLOAD.as_slice()),
            (dma_into_code, branching_payload.as_slice()),
        ] {
            let rom = rom_with_boot_and_payload(&boot, payload);
            for result in [
                run_deterministic_boot_capture(&rom, config).map(|_| ()),
                execute_boot_capture_run(&rom, config).map(|_| ()),
            ] {
                assert!(
                    matches!(result, Err(BootCaptureError::SaveDependentCapture { .. })),
                    "got {result:?}"
                );
            }
        }
        // A save DMA into non-code `.bss`/data adjacent to the payload is
        // trimmed out before receipt publication so the published bank carries
        // zero save-dependent bytes.
        let mut copied_tail = PAYLOAD_DMA.to_vec();
        copied_tail.extend_from_slice(&[
            0x3c08_a460, // lui $t0, 0xa460
            0x3c09_0020, // lui $t1, 0x0020
            0x3529_000c, // ori $t1, $t1, 0x000c
            0xad09_0000, // sw  $t1, 0($t0)
            0x3c09_0800, // lui $t1, 0x0800
            0xad09_0004, // sw  $t1, 4($t0)
            0x2409_0007, // addiu $t1, $zero, 7
            0xad09_000c, // sw  $t1, 0x0c($t0) (PI_WR_LEN)
        ]);
        copied_tail.extend_from_slice(&ENTER_PAYLOAD);
        let tail_rom = rom_with_boot_and_payload(&copied_tail, &RETURNING_PAYLOAD);
        let receipt = run_deterministic_boot_capture(&tail_rom, config)
            .expect("save DMA into non-code tail must trim cleanly");
        assert_eq!(receipt.banks.len(), 1);
        assert_eq!(receipt.banks[0].va_start, 0x8020_0000);
        assert_eq!(receipt.banks[0].va_end, 0x8020_000c);
        let snap = execute_boot_capture_run(&tail_rom, config)
            .expect("single-run contrast must apply the same tail trim");
        assert_eq!(snap.banks, receipt.banks);
    }

    #[test]
    fn pi_rd_len_stores_to_save_storage_and_the_copy_back_is_captured() {
        let boot = [
            // The first four-byte DMA skips the padding before jr on continuation.
            0x3c0e_8030, // lui $t6, 0x8030
            0x3c0f_2402, // lui $t7, 0x2402
            0x35ef_0001, // ori $t7, $t7, 1
            0xadcf_0000, // sw  $t7, 0($t6)
            0x3c0f_03e0, // lui $t7, 0x03e0
            0x35ef_0008, // ori $t7, $t7, 8
            0xadc0_0004, // sw  $zero, 4($t6)
            0xadcf_0008, // sw  $t7, 8($t6)
            0xadc0_000c, // sw  $zero, 0xc($t6)
            // PI_RD_LEN: RDRAM 0x0030_0000 -> save offset 0.
            0x3c08_a460, // lui $t0, 0xa460
            0x3c09_0030, // lui $t1, 0x0030
            0xad09_0000, // sw  $t1, 0($t0)
            0x3c09_0800, // lui $t1, 0x0800
            0xad09_0004, // sw  $t1, 4($t0)
            0x2409_0003, // addiu $t1, $zero, 3
            0xad09_0008, // sw  $t1, 8($t0)
            0x2409_0007, // addiu $t1, $zero, 7
            0xad09_0008, // continue from both advanced addresses
            // PI_WR_LEN: save offset 0 -> RDRAM 0x0020_0000.
            0x3c09_0800, // lui $t1, 0x0800
            0xad09_0004, // sw  $t1, 4($t0)
            0x3c09_0020, // lui $t1, 0x0020
            0xad09_0000, // sw  $t1, 0($t0)
            0x2409_000b, // addiu $t1, $zero, 11
            0xad09_000c, // sw  $t1, 0x0c($t0)
            0x3c08_8020, // lui $t0, 0x8020
            0x0100_0008, // jr  $t0
            0x0000_0000, // nop
        ];
        let (rom, run) = capture_boot_and_returning_payload(&boot);
        assert!(run.read.save);
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(4_096),
        )
        .unwrap();
        assert_eq!(receipt.banks.len(), 1);
        assert_eq!(receipt.banks[0].va_start, 0x8020_0000);
        assert_eq!(
            receipt.banks[0].bytes[..8],
            [0x24, 0x02, 0x00, 0x01, 0x03, 0xe0, 0x00, 0x08]
        );
    }

    #[test]
    fn unmodeled_save_accesses_fail_closed() {
        // A FlashRAM command without any detected save driver fails closed (no phantom SRAM).
        let bare_command = [
            0x3c08_a801, // lui $t0, 0xa801
            0x3c09_e100, // lui $t1, 0xe100
            0xad09_0000, // sw  $t1, 0($t0)
            0x03e0_0008, // jr  $ra
            0x0000_0000, // nop
        ];
        let err = run_deterministic_boot_capture(
            &rom_with_boot_and_payload(&bare_command, &[]),
            BootCaptureConfigV1::stop_at_first_launch(128),
        )
        .unwrap_err();
        assert!(
            matches!(&err, BootCaptureError::SaveDeviceRefused { detail } if detail.contains("no Domain-2 device for None")),
            "got {err:?}"
        );

        // A FlashRAM command under the banked-SRAM profile also fails closed.
        let sram_then_flash_cmd = [
            0x3c0a_a800, // lui $t2, 0xa800 (establishes direct Domain-2 SRAM)
            0x8d4b_0000, // lw  $t3, 0($t2)
            0x3c08_a801, // lui $t0, 0xa801
            0x3c09_e100, // lui $t1, 0xe100
            0xad09_0000, // sw  $t1, 0($t0)
            0x03e0_0008, // jr  $ra
            0x0000_0000, // nop
        ];
        let err = run_deterministic_boot_capture(
            &rom_with_boot_and_payload(&sram_then_flash_cmd, &[]),
            BootCaptureConfigV1::stop_at_first_launch(128),
        )
        .unwrap_err();
        assert!(
            matches!(&err, BootCaptureError::SaveDeviceRefused { detail } if detail.contains("banked-SRAM")),
            "got {err:?}"
        );

        // PI_RD_LEN aimed at cartridge ROM.
        let rom_write = [
            0x3c08_a460, // lui $t0, 0xa460
            0x3c09_1000, // lui $t1, 0x1000
            0xad09_0004, // sw  $t1, 4($t0)
            0x2409_000f, // addiu $t1, $zero, 15
            0xad09_0008, // sw  $t1, 8($t0)
            0x03e0_0008, // jr  $ra
            0x0000_0000, // nop
        ];
        let err = run_deterministic_boot_capture(
            &rom_with_boot_and_payload(&rom_write, &[]),
            BootCaptureConfigV1::stop_at_first_launch(128),
        )
        .unwrap_err();
        assert!(
            matches!(err, BootCaptureError::ExecutionFault { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn eeprom_boot_capture_backs_4k_and_16k_probes_and_enforces_save_fill_independence() {
        // Build a synthetic ROM whose boot bank carries either a 4K-only or
        // 16K-capable `osEepromProbe` + `__osEepStatus` (so `boot_device_profile`
        // infers `Eeprom4k` or `Eeprom16k`), executes an SI DMA round-trip from
        // RDRAM `0x0030_0000` -> PIF -> RDRAM `0x0030_0000`, and optionally
        // patches an executable word of the captured payload with the first
        // returned EEPROM byte (exercising save-fill dependence).
        fn build_eeprom_si_rom_with_payload(
            is_16k: bool,
            pif_frame_words: &[(u16, u32)],
            patch_code_from_pif_offset: Option<u16>,
            pass_pif_byte_in_a0: Option<u16>,
            payload: &[u32],
        ) -> NormalizedRom {
            let mut boot = Vec::<u32>::new();
            // Store the 64-byte PIF request at RDRAM `0x8030_0000`.
            boot.push(0x3c08_8030); // lui $t0, 0x8030
            for &(offset, word) in pif_frame_words {
                boot.push(0x3c09_0000 | (word >> 16));
                boot.push(0x3529_0000 | (word & 0xffff));
                boot.push(0xad09_0000 | u32::from(offset)); // sw $t1, offset($t0)
            }
            // Write PIF RAM via SI_PIF_ADDR_WR64B (0xa480_0010), then read back via
            // SI_PIF_ADDR_RD64B (0xa480_0004).
            boot.push(0x3c08_a480); // lui $t0, 0xa480
            boot.push(0x3c09_0030); // lui $t1, 0x0030
            boot.push(0x340a_07c0); // ori $t2, $zero, 0x07c0
            boot.push(0xad09_0000); // sw $t1, 0x0000($t0) (SI_DRAM_ADDR)
            boot.push(0xad0a_0010); // sw $t2, 0x0010($t0) (SI_PIF_ADDR_WR64B)
            boot.push(0xad09_0000); // sw $t1, 0x0000($t0) (SI_DRAM_ADDR)
            boot.push(0xad0a_0004); // sw $t2, 0x0004($t0) (SI_PIF_ADDR_RD64B)
            // After SI completes, DMA the payload from ROM 0x2000 into RDRAM 0x0020_0000.
            let payload_len_minus_1 = (payload.len() as u32 * 4) - 1;
            boot.push(0x3c08_a460); // lui $t0, 0xa460
            boot.push(0x3c09_0020); // lui $t1, 0x0020
            boot.push(0xad09_0000); // sw $t1, 0x0000($t0) (PI_DRAM_ADDR)
            boot.push(0x3c09_1000); // lui $t1, 0x1000
            boot.push(0x3529_2000); // ori $t1, $t1, 0x2000
            boot.push(0xad09_0004); // sw $t1, 0x0004($t0) (PI_CART_ADDR)
            boot.push(0x2409_0000 | payload_len_minus_1); // addiu $t1, $zero, len-1
            boot.push(0xad09_000c); // sw $t1, 0x000c($t0) (PI_WR_LEN)
            if let Some(byte_off) = patch_code_from_pif_offset {
                // Rewrite payload word 0 (`addiu $v0, $zero, <byte>`) using the
                // byte returned from PIF RAM at `0x8030_0000 + byte_off`.
                boot.push(0x3c08_8030); // lui $t0, 0x8030
                boot.push(0x9109_0000 | u32::from(byte_off)); // lbu $t1, byte_off($t0)
                boot.push(0x3c0a_2402); // lui $t2, 0x2402 (`addiu $v0, $zero, 0`)
                boot.push(0x0149_5025); // or  $t2, $t2, $t1
                boot.push(0x3c0b_8020); // lui $t3, 0x8020
                boot.push(0xad6a_0000); // sw  $t2, 0($t3)
            }
            if let Some(byte_off) = pass_pif_byte_in_a0 {
                boot.push(0x3c08_8030); // lui $t0, 0x8030
                boot.push(0x9104_0000 | u32::from(byte_off)); // lbu $a0, byte_off($t0)
            }
            boot.push(0x3c09_8020); // lui $t1, 0x8020
            boot.push(0x0120_0008); // jr $t1
            boot.push(0x0000_0000); // nop

            // Append unexecuted synthetic `__osEepStatus` + `osEepromProbe`
            // so `boot_device_profile` infers `Eeprom4k` or `Eeprom16k`.
            let rom_start = 0x8000_0400u32;
            let helper_vram = rom_start + (boot.len() as u32) * 4;
            boot.extend_from_slice(&[0x03e0_0008, 0x0000_0000]); // jr $ra; nop
            let status_vram = rom_start + (boot.len() as u32) * 4;
            let jal_helper = 0x0c00_0000 | ((helper_vram >> 2) & 0x03ff_ffff);
            let jal_status = 0x0c00_0000 | ((status_vram >> 2) & 0x03ff_ffff);
            boot.extend_from_slice(&[
                0x27bd_ffe0, // addiu $sp, $sp, -32
                0xafbf_0014, // sw $ra, 20($sp)
                0x2408_0001, // addiu $t0, $zero, 1
                0xa088_0004, // sb $t0, 4($a0)
                0x2409_0003, // addiu $t1, $zero, 3
                0xa089_0005, // sb $t1, 5($a0)
                0xa080_0006, // sb $zero, 6($a0)
                0x340a_00fe, // ori $t2, $zero, 0xfe
                0xa08a_000a, // sb $t2, 10($a0)
                jal_helper,
                0x0000_0000,
                jal_helper,
                0x0000_0000,
                0x8fbf_0014, // lw $ra, 20($sp)
                0x03e0_0008, // jr $ra
                0x27bd_0020, // addiu $sp, $sp, 32
            ]);
            if is_16k {
                boot.extend_from_slice(&[
                    0x27bd_ffe0, // addiu $sp, $sp, -32
                    0xafbf_0014, // sw $ra, 20($sp)
                    jal_helper,
                    0x0000_0000,
                    jal_status,
                    0x0000_0000,
                    0x97a8_0010, // lhu $t0, 16($sp)
                    0x3109_c000, // andi $t1, $t0, 0xc000
                    0x340a_8000, // ori  $t2, $zero, 0x8000
                    0x340b_c000, // ori  $t3, $zero, 0xc000
                    0x112a_0002, // beq  $t1, $t2, +2
                    0x2402_0001, // addiu $v0, $zero, 1
                    0x2402_0002, // addiu $v0, $zero, 2
                    jal_helper,
                    0x0000_0000,
                    0x8fbf_0014, // lw $ra, 20($sp)
                    0x03e0_0008, // jr $ra
                    0x27bd_0020, // addiu $sp, $sp, 32
                ]);
            } else {
                boot.extend_from_slice(&[
                    0x27bd_ffe0, // addiu $sp, $sp, -32
                    0xafbf_0014, // sw $ra, 20($sp)
                    jal_helper,
                    0x0000_0000,
                    jal_status,
                    0x0000_0000,
                    0x97a8_0010, // lhu $t0, 16($sp)
                    0x3109_8000, // andi $t1, $t0, 0x8000
                    0x1120_0002, // beq $t1, $zero, +2
                    0x2402_0000, // addiu $v0, $zero, 0
                    0x2402_0001, // addiu $v0, $zero, 1
                    jal_helper,
                    0x0000_0000,
                    0x8fbf_0014, // lw $ra, 20($sp)
                    0x03e0_0008, // jr $ra
                    0x27bd_0020, // addiu $sp, $sp, 32
                ]);
            }
            rom_with_boot_and_payload(&boot, payload)
        }

        fn build_eeprom_si_rom(
            is_16k: bool,
            pif_frame_words: &[(u16, u32)],
            patch_code_from_pif_offset: Option<u16>,
        ) -> NormalizedRom {
            let payload = [
                0x2402_0001, // addiu $v0, $zero, 1
                0x03e0_0008, // jr $ra
                0x0000_0000, // nop
                0x0000_0000, // nop
            ];
            build_eeprom_si_rom_with_payload(
                is_16k,
                pif_frame_words,
                patch_code_from_pif_offset,
                None,
                &payload,
            )
        }

        for (is_16k, expected_save, expected_id_lo) in [
            (false, fn64_runtime::SaveType::Eeprom4k, 0x80u32),
            (true, fn64_runtime::SaveType::Eeprom16k, 0xc0u32),
        ] {
            // 1. Controller-only SI DMA poll succeeds and infers the expected EEPROM type.
            let ctrl_rom = build_eeprom_si_rom(
                is_16k,
                &[
                    (0x00, 0x0104_01ff), // port 0 read_data
                    (0x04, 0xffff_fffe), // payload + 0xFE end
                    (0x3c, 0x0000_0001), // PIF control byte 0x01
                ],
                None,
            );
            let boot_bytes = &ctrl_rom.bytes[0x1000..ctrl_rom.bytes.len().min(0x10_1000)];
            assert_eq!(
                boot_device_profile(boot_bytes, 0x8000_0400).save_type(),
                Some(expected_save)
            );
            let ctrl_capture = run_deterministic_boot_capture(
                &ctrl_rom,
                BootCaptureConfigV1::stop_at_first_launch(256),
            )
            .expect("controller-only Joybus poll on EEPROM ROM must succeed");
            assert!(!ctrl_capture.banks.is_empty());

            // 2. Channel-4 EEPROM info probe (cmd 0x00) succeeds and returns the exact
            //    4K/16K Joybus identifier byte (0x80 vs 0xc0) deterministically without
            //    depending on save fill.
            let probe_rom = build_eeprom_si_rom(
                is_16k,
                &[
                    (0x00, 0x0000_0000), // skip ports 0..3
                    (0x04, 0x0103_00ff), // channel 4 info probe (tx=1, rx=3, cmd=0x00)
                    (0x08, 0xffff_fe00), // rx bytes [7..10] + 0xFE end
                    (0x3c, 0x0000_0001), // PIF control byte 0x01
                ],
                Some(0x08), // byte 8 is id_lo (0x80 for 4K, 0xc0 for 16K)
            );
            let probe_capture = run_deterministic_boot_capture(
                &probe_rom,
                BootCaptureConfigV1::stop_at_first_launch(256),
            )
            .expect("channel-4 EEPROM info probe must succeed deterministically");
            assert_eq!(probe_capture.banks.len(), 1);
            let word0 = u32::from_be_bytes(probe_capture.banks[0].bytes[..4].try_into().unwrap());
            assert_eq!(word0, 0x2402_0000 | expected_id_lo);

            // 3. Channel-4 EEPROM block read (cmd 0x04) whose result does NOT affect
            //    executable code passes fill-independence contrast cleanly.
            let read_independent_rom = build_eeprom_si_rom(
                is_16k,
                &[
                    (0x00, 0x0000_0000), // skip ports 0..3
                    (0x04, 0x0208_0400), // channel 4 read block 0 (tx=2, rx=8, cmd=0x04, blk=0)
                    (0x08, 0x0000_0000), // rx bytes 0..3
                    (0x0c, 0x0000_0000), // rx bytes 4..7
                    (0x10, 0xfe00_0000), // 0xFE end
                    (0x3c, 0x0000_0001), // PIF control byte 0x01
                ],
                None,
            );
            let independent_capture = run_deterministic_boot_capture(
                &read_independent_rom,
                BootCaptureConfigV1::stop_at_first_launch(256),
            )
            .expect("fill-independent EEPROM read must pass contrast");
            assert_eq!(independent_capture.banks.len(), 1);

            // 4. Channel-4 EEPROM block read (cmd 0x04) whose returned save byte alters
            //    executable code MUST fail closed with SaveDependentCapture.
            let read_dependent_rom = build_eeprom_si_rom(
                is_16k,
                &[
                    (0x00, 0x0000_0000), // skip ports 0..3
                    (0x04, 0x0208_0400), // channel 4 read block 0
                    (0x08, 0x0000_0000), // rx bytes 0..3 (offset 8..12)
                    (0x0c, 0x0000_0000), // rx bytes 4..7
                    (0x10, 0xfe00_0000), // 0xFE end
                    (0x3c, 0x0000_0001), // PIF control byte 0x01
                ],
                Some(0x08), // patches payload word 0 with EEPROM byte 0 (0xff vs 0x5a)
            );
            let err = run_deterministic_boot_capture(
                &read_dependent_rom,
                BootCaptureConfigV1::stop_at_first_launch(256),
            )
            .expect_err("EEPROM save-dependent executable code must fail closed");
            assert!(
                matches!(err, BootCaptureError::SaveDependentCapture { .. }),
                "expected SaveDependentCapture for {expected_save:?}, got {err:?}"
            );

            // 5. Save-dependent branch inside a 100% byte-identical captured bank
            //    (canonical 0xff takes arm A at 0x8020_0014; contrast 0x5a takes
            //    arm B at 0x8020_000c) MUST still fail closed with SaveDependentCapture.
            let branch_payload = [
                0x2408_00ffu32, // 0x8020_0000: addiu $t0, $zero, 0xff
                0x1088_0003,    // 0x8020_0004: beq   $a0, $t0, +3 -> 0x8020_0014
                0x0000_0000,    // 0x8020_0008: nop
                0x03e0_0008,    // 0x8020_000c: jr    $ra (contrast arm: 0x5a)
                0x2402_0002,    // 0x8020_0010: addiu $v0, $zero, 2
                0x03e0_0008,    // 0x8020_0014: jr    $ra (canonical arm: 0xff)
                0x2402_0001,    // 0x8020_0018: addiu $v0, $zero, 1
                0x0000_0000,    // 0x8020_001c: nop
            ];
            let branch_dependent_rom = build_eeprom_si_rom_with_payload(
                is_16k,
                &[
                    (0x00, 0x0000_0000), // skip ports 0..3
                    (0x04, 0x0208_0400), // channel 4 read block 0
                    (0x08, 0x0000_0000), // rx bytes 0..3 (offset 8..12)
                    (0x0c, 0x0000_0000), // rx bytes 4..7
                    (0x10, 0xfe00_0000), // 0xFE end
                    (0x3c, 0x0000_0001), // PIF control byte 0x01
                ],
                None,
                Some(0x08), // pass EEPROM byte 0 in $a0
                &branch_payload,
            );
            let branch_err = run_deterministic_boot_capture(
                &branch_dependent_rom,
                BootCaptureConfigV1::stop_at_first_launch(256),
            )
            .expect_err("EEPROM save-dependent branch inside identical bank must fail closed");
            assert!(
                matches!(branch_err, BootCaptureError::SaveDependentCapture { .. }),
                "expected SaveDependentCapture on branch divergence for {expected_save:?}, got {branch_err:?}"
            );
        }
    }

    const SLOT: u32 = 0x8020_0000;

    /// `addiu $v0, $zero, <value>`
    const fn returns(value: u32) -> u32 {
        0x2402_0000 | value
    }

    /// A ROM whose payload `i` at `0x2000 + i * 0x100` returns `i + 1`, and a
    /// boot that runs `steps` with `$ra` preserved.
    fn slot_rom(steps: &[Vec<u32>]) -> NormalizedRom {
        let mut boot = vec![0x03e0_8025]; // or $s0, $ra, $zero
        boot.extend(steps.concat());
        boot.extend_from_slice(&[
            0x0200_f825, // or $ra, $s0, $zero
            0x03e0_0008, // jr $ra
            0x0000_0000,
        ]);
        let mut payloads = vec![0; 0x40 * 9];
        for slot in 0..9 {
            payloads[slot * 0x40..][..3]
                .copy_from_slice(&[returns(slot as u32 + 1), 0x03e0_0008, 0]);
        }
        rom_with_boot_and_payload(&boot, &payloads)
    }

    /// PI DMA payload `index` into the slot and call it.
    fn load_and_call(index: u32) -> Vec<u32> {
        vec![
            0x3c08_a460,                          // lui   $t0, 0xa460
            0x3c09_0020,                          // lui   $t1, 0x0020
            0xad09_0000,                          // sw    $t1, 0($t0)
            0x3c09_1000,                          // lui   $t1, 0x1000
            0x3529_0000 | (0x2000 + index * 0x100), // ori $t1, $t1, ...
            0xad09_0004,                          // sw    $t1, 4($t0)
            0x2409_000b,                          // addiu $t1, $zero, 11
            0xad09_000c,                          // sw    $t1, 0x0c($t0)
            0x0c08_0000,                          // jal   0x8020_0000
            0x0000_0000,
        ]
    }

    fn capture_slot(steps: &[Vec<u32>]) -> (NormalizedRom, BootCaptureReceiptV1) {
        let rom = slot_rom(steps);
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(4_096),
        )
        .unwrap();
        validate_boot_capture_receipt(&receipt, &rom).unwrap();
        (rom, receipt)
    }

    fn slot_images(receipt: &BootCaptureReceiptV1) -> Vec<(&str, u32, u8)> {
        receipt
            .banks
            .iter()
            .map(|bank| (bank.bank.as_str(), bank.generation, bank.bytes[3]))
            .collect()
    }

    fn admit(
        rom: &NormalizedRom,
        receipt: &BootCaptureReceiptV1,
    ) -> Result<usize, BootCaptureError> {
        let mut facts = FactDb::new();
        seed_synthetic_boot_bank_facts(&mut facts);
        admit_boot_capture_receipt(rom, &mut facts, receipt).map(|admitted| admitted.len())
    }

    #[test]
    fn a_slot_loaded_twice_with_different_code_keeps_two_generations() {
        let (rom, receipt) = capture_slot(&[load_and_call(0), load_and_call(1)]);
        assert_eq!(
            slot_images(&receipt),
            [
                ("boot_capture_80200000", 0, 1),
                ("boot_capture_80200000_g1", 1, 2),
            ]
        );
        for bank in &receipt.banks {
            assert_eq!((bank.va_start, bank.va_end), (SLOT, SLOT + 12));
            assert_eq!(bank.seed_roots, [SLOT]);
        }
        assert!(receipt.is_generational());
        assert_eq!(receipt.superseded_banks, 1);
        let json = serde_json::to_string(&receipt).unwrap();
        assert!(json.contains("\"generation\":1") && !json.contains("\"generation\":0"));
        assert!(json.contains("\"superseded_banks\":1"));
        assert_eq!(
            serde_json::from_str::<BootCaptureReceiptV1>(&json).unwrap(),
            receipt
        );

        // Both generations admit cleanly with distinct generation-bound evaluators.
        assert_eq!(admit(&rom, &receipt), Ok(2));
        let g0_bytes = rederive_boot_capture_physical_span_v1(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(4_096),
            0x0020_0000,
            12,
            0,
        )
        .unwrap();
        let g1_bytes = rederive_boot_capture_physical_span_v1(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(4_096),
            0x0020_0000,
            12,
            1,
        )
        .unwrap();
        assert_eq!(g0_bytes, receipt.banks[0].bytes);
        assert_eq!(g1_bytes, receipt.banks[1].bytes);
        assert_ne!(g0_bytes, g1_bytes);
        assert!(matches!(
            rederive_boot_capture_physical_span_v1(
                &rom,
                BootCaptureConfigV1::stop_at_first_launch(4_096),
                0x0020_0000,
                12,
                2,
            ),
            Err(BootCaptureError::RederivationFailed { .. })
        ));

        // Stripping the later generation or forging superseded_banks fails rederivation.
        let mut first_only = receipt.clone();
        first_only.banks.truncate(1);
        assert_eq!(
            admit(&rom, &first_only),
            Err(BootCaptureError::RederivationMismatch {
                bank: "boot_capture_80200000".to_owned()
            })
        );
        let mut forged_non_gen = receipt.clone();
        forged_non_gen.superseded_banks = 0;
        assert_eq!(
            admit(&rom, &forged_non_gen),
            Err(BootCaptureError::RederivationMismatch {
                bank: "boot_capture_80200000".to_owned()
            })
        );

        // Tampering with a generation's bytes/digest fails validation or rederivation.
        let mut tampered = receipt.clone();
        tampered.banks[1].bytes[3] ^= 1;
        assert!(matches!(
            admit(&rom, &tampered),
            Err(BootCaptureError::BankDigestMismatch { .. })
        ));
        tampered.banks[1].bytes_sha256 = sha256_hex(&tampered.banks[1].bytes);
        assert_eq!(
            admit(&rom, &tampered),
            Err(BootCaptureError::RederivationMismatch {
                bank: "boot_capture_80200000".to_owned()
            })
        );

        // Without the generations the two banks collide.
        let mut flat = receipt.clone();
        flat.banks[1].generation = 0;
        assert!(matches!(
            validate_boot_capture_receipt(&flat, &rom),
            Err(BootCaptureError::OverlappingPhysicalSpans { .. })
        ));
    }

    #[test]
    fn reloading_the_same_code_is_one_admissible_generation() {
        let (rom, receipt) = capture_slot(&[load_and_call(0), load_and_call(0)]);
        assert_eq!(slot_images(&receipt), [("boot_capture_80200000", 0, 1)]);
        assert!(!serde_json::to_string(&receipt).unwrap().contains("\"generation\""));
        assert_eq!(admit(&rom, &receipt), Ok(1));
    }

    #[test]
    fn alternating_loads_keep_one_bank_per_image() {
        let steps: Vec<_> = (0..20).map(|step| load_and_call(step % 2)).collect();
        let (_, receipt) = capture_slot(&steps);
        assert_eq!(
            slot_images(&receipt),
            [
                ("boot_capture_80200000", 0, 1),
                ("boot_capture_80200000_g1", 1, 2),
            ]
        );
    }

    #[test]
    fn a_page_holds_eight_generations_and_refuses_a_ninth() {
        let steps: Vec<_> = (0..8).map(load_and_call).collect();
        let (_, receipt) = capture_slot(&steps);
        let generations: Vec<u32> = receipt.banks.iter().map(|bank| bank.generation).collect();
        assert_eq!(generations, (0..8).collect::<Vec<_>>());

        let steps: Vec<_> = (0..9).map(load_and_call).collect();
        assert_eq!(
            run_deterministic_boot_capture(
                &slot_rom(&steps),
                BootCaptureConfigV1::stop_at_first_launch(4_096),
            ),
            Err(BootCaptureError::GenerationCapExceeded {
                cap: GenerationCap::PerPage,
                physical_address: 0x0020_0000,
            })
        );
    }

    #[test]
    fn a_cpu_copy_over_run_code_keeps_the_whole_earlier_image() {
        // Store a three-word routine one word at a time, call it, then store
        // different words over it, again one at a time.
        let store = |value: u32| {
            vec![
                0x3c08_8020,                      // lui $t0, 0x8020
                0x3c09_0000 | (returns(value) >> 16), // lui $t1, ...
                0x3529_0000 | value,              // ori $t1, $t1, value
                0xad09_0000,                      // sw  $t1, 0($t0)
                0x3c09_03e0,                      // lui $t1, 0x03e0
                0x3529_0008,                      // ori $t1, $t1, 8
                0xad09_0004,                      // sw  $t1, 4($t0)
                0xad00_0008,                      // sw  $zero, 8($t0)
                0x0c08_0000,                      // jal 0x8020_0000
                0x0000_0000,
            ]
        };
        let (_, receipt) = capture_slot(&[store(41), store(42)]);
        assert_eq!(
            slot_images(&receipt),
            [
                ("boot_capture_80200000", 0, 41),
                ("boot_capture_80200000_g1", 1, 42),
            ]
        );
        for bank in &receipt.banks {
            assert_eq!(bank.bytes[4..], [0x03, 0xe0, 0x00, 0x08, 0, 0, 0, 0]);
        }
    }

    #[test]
    fn run_code_cleared_afterwards_is_admitted_as_generational() {
        let clear = vec![
            0x3c08_8020, // lui $t0, 0x8020
            0xad00_0000, // sw  $zero, 0($t0)
            0xad00_0004, // sw  $zero, 4($t0)
        ];
        let (rom, receipt) = capture_slot(&[load_and_call(0), clear]);
        assert_eq!(slot_images(&receipt), [("boot_capture_80200000", 0, 1)]);
        assert_eq!(receipt.superseded_banks, 1);
        assert!(receipt.is_generational());
        assert_eq!(admit(&rom, &receipt), Ok(1));

        // Forging superseded_banks = 0 on a cleared-afterwards receipt must fail.
        let mut forged = receipt.clone();
        forged.superseded_banks = 0;
        assert_eq!(
            admit(&rom, &forged),
            Err(BootCaptureError::RederivationMismatch {
                bank: "boot_capture_80200000".to_owned()
            })
        );
    }

    /// Point the PI at `cart` and `dram`, then write `len - 1` to the length
    /// register at `register`.
    fn pi_transfer(dram: u32, cart: u32, len: u32, register: u32) -> Vec<u32> {
        let load = |value: u32| [0x3c09_0000 | (value >> 16), 0x3529_0000 | (value & 0xffff)];
        let mut words = vec![0x3c08_a460]; // lui $t0, 0xa460
        words.extend(load(dram));
        words.push(0xad09_0000); // sw $t1, 0($t0)
        words.extend(load(cart));
        words.push(0xad09_0004); // sw $t1, 4($t0)
        words.extend(load(len - 1));
        words.push(0xad09_0000 | register); // sw $t1, register($t0)
        words
    }

    const PI_RD_LEN: u32 = 0x08;
    const PI_WR_LEN: u32 = 0x0c;

    #[test]
    fn a_pi_dma_needs_its_whole_range_behind_one_device() {
        let config = BootCaptureConfigV1::stop_at_first_launch(256);
        // Open bus above the 29-bit mask of a save address, and transfers
        // that run past the end of the save window or of the ROM window.
        for (cart, len) in [
            (0xa801_0000u32, 8),
            (0xb000_2000, 8),
            (0x0fff_fffe, 8),
            (0x1fbf_fffe, 8),
        ] {
            let mut boot = pi_transfer(0x0020_0000, cart, len, PI_WR_LEN);
            boot.extend_from_slice(&[0x03e0_0008, 0x0000_0000]);
            let result =
                run_deterministic_boot_capture(&rom_with_boot_and_payload(&boot, &[]), config);
            assert!(
                matches!(result, Err(BootCaptureError::InvalidPiDma { cart_addr, .. }) if cart_addr == cart),
                "{cart:#x}+{len}: got {result:?}"
            );
        }
        for cart in [0xa801_0000u32, 0x0fff_fffe] {
            let mut boot = pi_transfer(0x0020_0000, cart, 8, PI_RD_LEN);
            boot.extend_from_slice(&[0x03e0_0008, 0x0000_0000]);
            let result =
                run_deterministic_boot_capture(&rom_with_boot_and_payload(&boot, &[]), config);
            assert!(
                matches!(
                    result,
                    Err(BootCaptureError::InvalidPiDma { .. }
                        | BootCaptureError::ExecutionFault { .. })
                ),
                "{cart:#x}: got {result:?}"
            );
        }
    }

    #[test]
    fn an_instruction_that_dmas_onto_itself_is_refused() {
        // The payload runs at 0x8020_0000 and starts a 4-byte PI DMA over the
        // store that starts it, from other bytes or from its own. The store is
        // 8-aligned: a PI DMA writes nothing 4 bytes into a block.
        let payload = |source: u32| {
            let mut words = vec![0x0000_0000];
            words.extend(pi_transfer(0x0020_0028, source, 4, PI_WR_LEN));
            words.extend_from_slice(&[0x03e0_0008, 0x0000_0000]);
            words
        };
        let kicked = payload(0x1000_2000);
        assert_eq!(kicked[10], 0xad09_000c);
        let same_bytes = payload(0x1000_2028);
        // The store sits in the delay slot of the jump it overwrites.
        let mut delay_slot = payload(0x1000_2000);
        delay_slot.swap(10, 11);
        let make_boot = || {
            let mut boot = vec![0x03e0_8025]; // or $s0, $ra, $zero
            boot.extend(pi_transfer(0x0020_0000, 0x1000_2000, 56, PI_WR_LEN));
            boot.extend_from_slice(&[0x0c08_0000, 0x0000_0000]); // jal 0x8020_0000
            boot.extend_from_slice(&[0x0200_f825, 0x03e0_0008, 0x0000_0000]);
            boot
        };
        for payload in [kicked, delay_slot] {
            let result = run_deterministic_boot_capture(
                &rom_with_boot_and_payload(&make_boot(), &payload),
                BootCaptureConfigV1::stop_at_first_launch(4_096),
            );
            assert_eq!(
                result,
                Err(BootCaptureError::CapturedCodeOverwrittenDuringBoot {
                    physical_address: 0x0020_0028
                })
            );
        }
        // Rewriting a word with its identical instruction bytes does not mutate code.
        let same_receipt = run_deterministic_boot_capture(
            &rom_with_boot_and_payload(&make_boot(), &same_bytes),
            BootCaptureConfigV1::stop_at_first_launch(4_096),
        )
        .expect("identical same-unit PI DMA self-rewrite must succeed");
        assert_eq!(same_receipt.banks.len(), 1);
        assert_eq!(same_receipt.banks[0].generation, 0);
        assert_eq!(same_receipt.banks[0].va_start, 0x8020_0000);
    }

    /// `lui $t0, 0x8020`, then a `sw` of `value` at `offset` from it.
    fn store_word(offset: u32, value: u32) -> Vec<u32> {
        vec![
            0x3c08_8020,
            0x3c09_0000 | (value >> 16),
            0x3529_0000 | (value & 0xffff),
            0xad09_0000 | offset,
        ]
    }

    /// `jal` to `0x8020_0000 + offset`.
    fn call(offset: u32) -> Vec<u32> {
        vec![0x0c08_0000 | (offset >> 2), 0x0000_0000]
    }

    /// Load `[1, 1, jr $ra, nop]` to `0x8020_0000` and call its second word.
    fn load_and_enter_second_word() -> Vec<u32> {
        let mut steps = pi_transfer(0x0020_0000, 0x1000_2000, 16, PI_WR_LEN);
        steps.extend(call(4));
        steps
    }

    fn capture_second_word_slot(steps: &[Vec<u32>]) -> BootCaptureReceiptV1 {
        let mut boot = vec![0x03e0_8025]; // or $s0, $ra, $zero
        boot.extend(load_and_enter_second_word());
        boot.extend(steps.concat());
        boot.extend_from_slice(&[0x0200_f825, 0x03e0_0008, 0x0000_0000]);
        let payload = [returns(1), returns(1), 0x03e0_0008, 0x0000_0000];
        let rom = rom_with_boot_and_payload(&boot, &payload);
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(4_096),
        )
        .unwrap();
        validate_boot_capture_receipt(&receipt, &rom).unwrap();
        receipt
    }

    fn words(bank: &BootCaptureBankV1) -> Vec<u32> {
        bank.bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| u32::from_be_bytes(*word))
            .collect()
    }

    #[test]
    fn a_superseded_image_holds_no_word_stored_after_its_code_last_ran() {
        // The word nothing entered is replaced first, once or twice, so the
        // overwrite of executed code comes a store later.
        let once = vec![store_word(0, returns(2))];
        let twice = vec![store_word(0, returns(3)), store_word(0, returns(2))];
        for first_word in [once, twice] {
            let mut steps = first_word;
            steps.push(store_word(4, returns(2)));
            steps.push(call(4));
            let receipt = capture_second_word_slot(&steps);
            let images: Vec<_> = receipt
                .banks
                .iter()
                .map(|bank| (bank.generation, words(bank)))
                .collect();
            assert_eq!(
                images,
                [
                    (0, vec![returns(1), returns(1), 0x03e0_0008, 0]),
                    (1, vec![returns(2), returns(2), 0x03e0_0008, 0]),
                ]
            );
        }
    }

    #[test]
    fn code_loaded_beside_a_slot_after_it_ran_is_not_part_of_the_old_image() {
        // `jr $ra; nop` lands after the slot and runs, then the slot is replaced.
        let steps = [
            store_word(0x10, 0x03e0_0008),
            store_word(0x14, 0),
            call(0x10),
            store_word(0, returns(2)),
            store_word(4, returns(2)),
            call(4),
        ];
        let receipt = capture_second_word_slot(&steps);
        assert_eq!(receipt.banks.len(), 2);
        let old = &receipt.banks[0];
        assert_eq!(words(old), [returns(1), returns(1), 0x03e0_0008, 0]);
        assert_eq!(old.seed_roots, [SLOT + 4]);
        let last = &receipt.banks[1];
        assert_eq!(
            words(last),
            [returns(2), returns(2), 0x03e0_0008, 0, 0x03e0_0008, 0]
        );
        assert_eq!(last.seed_roots, [SLOT + 4, SLOT + 0x10]);
    }

    #[test]
    fn a_boot_copy_word_rewritten_in_place_is_still_superseded_with_its_span() {
        // A KUSEG alias runs a boot-copy routine nothing has written, then boot
        // stores its first word back unchanged and clears all three words.
        let boot = [
            0x4080_2800, // mtc0  $zero, PageMask
            0x3c08_0020, // lui   $t0, 0x0020
            0x4088_5000, // mtc0  $t0, EntryHi
            0x2408_001b, // addiu $t0, $zero, 0x1b
            0x4088_1000, // mtc0  $t0, EntryLo0
            0x2408_0001, // addiu $t0, $zero, 1
            0x4088_1800, // mtc0  $t0, EntryLo1
            0x4080_0000, // mtc0  $zero, Index
            0x4200_0002, // tlbwi
            0x03e0_8025, // or    $s0, $ra, $zero
            0x3c08_0020, // lui   $t0, 0x0020
            0x3508_0800, // ori   $t0, $t0, 0x0800
            0x0100_f809, // jalr  $t0
            0x0000_0000, // nop
            0x3c09_8000, // lui   $t1, 0x8000
            0x8d2a_0800, // lw    $t2, 0x0800($t1)
            0xad2a_0800, // sw    $t2, 0x0800($t1) (same value)
            0xad20_0800, // sw    $zero, 0x0800($t1)
            0xad20_0804, // sw    $zero, 0x0804($t1)
            0x0200_f825, // or    $ra, $s0, $zero
            0x03e0_0008, // jr    $ra
            0x0000_0000, // nop
        ];
        let mut raw = vec![0u8; 0x3000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, 0x8000_0400);
        for (i, &word) in boot.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + i * 4, word);
        }
        // PA 0x800 is ROM 0x1400 of the boot copy.
        for (i, word) in [returns(0x77), 0x03e0_0008, 0].into_iter().enumerate() {
            put_u32(&mut raw, 0x1400 + i * 4, word);
        }
        let rom = normalize(&raw).unwrap();
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(4_096),
        )
        .unwrap();
        // Nothing runs the cleared words, so the old image is the only bank.
        assert_eq!(receipt.banks.len(), 1, "{:?}", receipt.banks);
        let old = &receipt.banks[0];
        assert_eq!(old.generation, 0);
        let at = usize::try_from(0x800 - old.physical_start).unwrap();
        assert_eq!(words(old)[at / 4], returns(0x77));
    }

    /// `jalr` to `0x8020_0000` through KSEG0.
    const CALL_LOW: [u32; 3] = [0x3c08_8020, 0x0100_f809, 0x0000_0000];
    /// `jalr` to `0x8020_0008` through KSEG1.
    const CALL_HIGH_UNCACHED: [u32; 4] = [0x3c08_a020, 0x3508_0008, 0x0100_f809, 0x0000_0000];

    /// Two adjacent 8-byte routines, `jr $ra` with a value in the delay slot.
    const NEIGHBORS: [u32; 4] = [0x03e0_0008, returns(1), 0x03e0_0008, returns(2)];

    /// Load [`NEIGHBORS`] at `0x8020_0000`, run one through each segment, then
    /// `steps`.
    fn neighbor_rom(steps: &[Vec<u32>], other_payload: &[u32]) -> NormalizedRom {
        let mut boot = vec![0x03e0_8025]; // or $s0, $ra, $zero
        boot.extend(pi_transfer(0x0020_0000, 0x1000_2000, 16, PI_WR_LEN));
        boot.extend_from_slice(&CALL_LOW);
        boot.extend_from_slice(&CALL_HIGH_UNCACHED);
        boot.extend(steps.concat());
        boot.extend_from_slice(&[0x0200_f825, 0x03e0_0008, 0x0000_0000]);
        // ROM 0x2000: the routines. 0x2040: `other_payload`. 0x2800: zeros.
        let mut payload = vec![0; 0x20];
        payload[..4].copy_from_slice(&NEIGHBORS);
        payload[0x10..0x10 + other_payload.len()].copy_from_slice(other_payload);
        rom_with_boot_and_payload(&boot, &payload)
    }

    /// The ways boot clears both routines: one DMA, or a store per word in
    /// either order.
    fn neighbor_clears() -> [Vec<u32>; 3] {
        let stores = |offsets: [u32; 4]| {
            let mut words = vec![0x3c09_8020]; // lui $t1, 0x8020
            words.extend(offsets.map(|offset| 0xad20_0000 | offset)); // sw $zero
            words
        };
        [
            pi_transfer(0x0020_0000, 0x1000_2800, 16, PI_WR_LEN),
            stores([0, 4, 8, 12]),
            stores([8, 12, 0, 4]),
        ]
    }

    fn neighbor_banks(receipt: &BootCaptureReceiptV1) -> Vec<(&str, u32, Vec<u32>)> {
        receipt
            .banks
            .iter()
            .map(|bank| (bank.bank.as_str(), bank.generation, words(bank)))
            .collect()
    }

    fn the_two_neighbors() -> [(&'static str, u32, Vec<u32>); 2] {
        [
            ("boot_capture_80200000", 0, NEIGHBORS[..2].to_vec()),
            ("boot_capture_a0200008", 0, NEIGHBORS[2..].to_vec()),
        ]
    }

    #[test]
    fn differently_mapped_neighbors_keep_their_boundary_across_a_reload() {
        let config = BootCaptureConfigV1::stop_at_first_launch(4_096);
        for clear in neighbor_clears() {
            let rom = neighbor_rom(
                &[
                    clear,
                    pi_transfer(0x0020_0000, 0x1000_2000, 16, PI_WR_LEN),
                    CALL_LOW.to_vec(),
                    CALL_HIGH_UNCACHED.to_vec(),
                ],
                &[],
            );
            let receipt = run_deterministic_boot_capture(&rom, config).unwrap();
            assert_eq!(neighbor_banks(&receipt), the_two_neighbors());
            assert_eq!(admit(&rom, &receipt), Ok(2));
        }
    }

    #[test]
    fn a_reloaded_neighbor_that_does_not_run_again_still_bounds_the_one_that_does() {
        for clear in neighbor_clears() {
            let rom = neighbor_rom(
                &[
                    clear,
                    pi_transfer(0x0020_0000, 0x1000_2000, 16, PI_WR_LEN),
                    CALL_LOW.to_vec(),
                ],
                &[],
            );
            let receipt = run_deterministic_boot_capture(
                &rom,
                BootCaptureConfigV1::stop_at_first_launch(4_096),
            )
            .unwrap();
            assert_eq!(neighbor_banks(&receipt), the_two_neighbors());
        }
    }

    #[test]
    fn different_code_over_old_neighbors_is_not_split_at_their_boundary() {
        // One routine of four words, run from its start, crosses the old edge.
        let longer = [returns(3), returns(4), 0x03e0_0008, returns(5)];
        for clear in neighbor_clears() {
            let rom = neighbor_rom(
                &[
                    clear,
                    pi_transfer(0x0020_0000, 0x1000_2040, 16, PI_WR_LEN),
                    CALL_LOW.to_vec(),
                ],
                &longer,
            );
            let receipt = run_deterministic_boot_capture(
                &rom,
                BootCaptureConfigV1::stop_at_first_launch(4_096),
            )
            .unwrap();
            let mut expected = the_two_neighbors().to_vec();
            expected.insert(1, ("boot_capture_80200000_g1", 1, longer.to_vec()));
            assert_eq!(neighbor_banks(&receipt), expected);
        }
    }

    #[test]
    fn post_unpack_sp_status_dpc_start_and_delay_slot_launch_stops() {
        // Test 3 variants: SP_STATUS clear-halt (proving both-bits 0x3 is a
        // no-op via exact retired_instructions), DPC_START, and delay-slot
        // SP_MEM_ADDR (`b .; sw $zero, 0($t0)` so failing to stop would spin).
        // Boot executes 11 instructions before entering payload at 0x8020_0000.
        let variants: &[(&str, u32, &[u32])] = &[
            (
                "sp_status_clear_halt",
                15, // 11 boot + 4 preceding payload instructions (stops on 2nd sw, NOT 1st 0x3 no-op which would retire 13)
                &[
                    0x3c08_a404, // lui   $t0, 0xa404
                    0x2409_0003, // addiu $t1, $zero, 0x3 (both clear+set halt: no-op)
                    0xad09_0010, // sw    $t1, 0x10($t0)
                    0x2409_0001, // addiu $t1, $zero, 0x1 (clear halt -> stop)
                    0xad09_0010, // sw    $t1, 0x10($t0)
                    0x1000_ffff, // b     .
                    0x0000_0000, // nop
                ],
            ),
            (
                "dpc_start",
                13, // 11 boot + 2 preceding payload instructions
                &[
                    0x2402_0001, // addiu $v0, $zero, 1
                    0x3c08_a410, // lui   $t0, 0xa410
                    0xad00_0000, // sw    $zero, 0($t0) (DPC_START -> stop)
                    0x1000_ffff, // b     .
                    0x0000_0000, // nop
                ],
            ),
            (
                "delay_slot_launch",
                12, // 11 boot + 1 lui (2-instruction branch+delay-slot unit faults on launch store before retiring)
                &[
                    0x3c08_a404, // lui   $t0, 0xa404
                    0x1000_ffff, // b     . (would exhaust budget if launch ignored)
                    0xad00_0000, // sw    $zero, 0($t0) (launch in delay slot -> stop)
                ],
            ),
        ];

        for &(label, expected_retired, payload_words) in variants {
            let mut raw = vec![0u8; 0x3000];
            raw[0..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
            raw[8..12].copy_from_slice(&0x8000_0400u32.to_be_bytes());
            for (i, &w) in payload_words.iter().enumerate() {
                put_u32(&mut raw, 0x2000 + i * 4, w);
            }
            let payload_len_minus_1 = (payload_words.len() * 4 - 1) as u32;
            let boot_words: &[u32] = &[
                0x3c08_a460,
                0x3c09_0020,
                0xad09_0000,
                0x3c09_1000,
                0x3529_2000,
                0xad09_0004,
                0x2409_0000 | payload_len_minus_1,
                0xad09_000c,
                0x3c08_8020,
                0x0100_0008,
                0x0000_0000,
            ];
            for (i, &w) in boot_words.iter().enumerate() {
                put_u32(&mut raw, 0x1000 + i * 4, w);
            }

            let rom = normalize(&raw).unwrap();
            let receipt = run_deterministic_boot_capture(
                &rom,
                BootCaptureConfigV1::stop_at_first_launch(100_000),
            )
            .unwrap_or_else(|e| panic!("{label}: expected clean stop, got {e:?}"));
            assert_eq!(
                receipt.retired_instructions, expected_retired,
                "{label}: expected exact stop at {expected_retired} retired instructions"
            );
            assert_eq!(receipt.banks.len(), 1, "{label}: expected 1 captured bank");
            assert_eq!(receipt.banks[0].bank, "boot_capture_80200000");
        }
    }

    #[test]
    fn kuseg_tlb_alias_of_ipl3_boot_phys_captures_and_negative_controls_fail_closed() {
        // Boot at 0x8000_0400 maps KUSEG [0x0020_0000, 0x0020_1000) -> PA [0x0000_0000, 0x0000_1000)
        // via 4 KiB TLB EntryLo0 (PA 0x0000_0000, V|G) and jumps to KUSEG 0x0020_0440,
        // which aliases IPL3-loaded boot physical RDRAM at PA 0x0000_0440.
        let mut raw = vec![0u8; 0x3000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, 0x8000_0400);

        let boot_words: &[u32] = &[
            0x4080_2800, // mtc0  $zero, PageMask (4 KiB pages)
            0x3c08_0020, // lui   $t0, 0x0020     (EntryHi VPN2 = 0x0020_0000)
            0x4088_5000, // mtc0  $t0, EntryHi
            0x2408_001b, // addiu $t0, $zero, 0x1b (EntryLo0: PFN=0, C=3, D=0, V=1, G=1)
            0x4088_1000, // mtc0  $t0, EntryLo0
            0x2408_0001, // addiu $t0, $zero, 0x01 (EntryLo1: invalid, G=1)
            0x4088_1800, // mtc0  $t0, EntryLo1
            0x4080_0000, // mtc0  $zero, Index (slot 0)
            0x4200_0002, // tlbwi
            0x3c08_0020, // lui   $t0, 0x0020
            0x3508_0440, // ori   $t0, $t0, 0x0440
            0x0100_0008, // jr    $t0
            0x0000_0000, // nop
        ];
        for (i, &w) in boot_words.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + i * 4, w);
        }
        // Code at PA 0x0000_0440 (ROM 0x1040), reached via KUSEG alias 0x0020_0440:
        put_u32(&mut raw, 0x1040, 0x2402_0077); // addiu $v0, $zero, 0x77
        put_u32(&mut raw, 0x1044, 0x03e0_0008); // jr    $ra
        put_u32(&mut raw, 0x1048, 0x0000_0000); // nop

        let rom = normalize(&raw).unwrap();
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(2_048),
        )
        .expect("KUSEG TLB alias of IPL3 boot physical RDRAM must capture cleanly");

        assert_eq!(receipt.banks.len(), 1);
        let bank = &receipt.banks[0];
        assert_eq!(bank.bank, "boot_capture_00200400");
        // Low-memory exception page [0x0000, 0x0400) must be strictly excluded.
        assert_eq!(bank.va_start, 0x0020_0400);
        assert_eq!(bank.va_end, 0x0020_1000);
        assert_eq!(bank.physical_start, 0x0000_0400);
        assert_eq!(bank.seed_roots, vec![0x0020_0440]);

        let mut facts = FactDb::new();
        seed_synthetic_boot_bank_facts(&mut facts);
        let admitted = admit_boot_capture_receipt(&rom, &mut facts, &receipt)
            .expect("KUSEG boot-phys alias receipt must admit cleanly");
        assert_eq!(admitted.len(), 1);

        // Negative control 1: KUSEG TLB mapped to UNWRITTEN physical RDRAM outside boot_phys
        // (PFN = 0x200 => PA 0x0020_0000) must STILL fail closed with ExecutedUnwrittenRdram.
        let mut unwritten_raw = raw.clone();
        // EntryLo0: PFN = 0x200 << 6 = 0x8000 | 0x1b = 0x801b
        put_u32(&mut unwritten_raw, 0x100c, 0x3408_801b); // ori $t0, $zero, 0x801b
        let unwritten_rom = normalize(&unwritten_raw).unwrap();
        let err = run_deterministic_boot_capture(
            &unwritten_rom,
            BootCaptureConfigV1::stop_at_first_launch(2_048),
        )
        .unwrap_err();
        assert!(
            matches!(
                err,
                BootCaptureError::ExecutedUnwrittenRdram {
                    pc: 0x0020_0440,
                    physical_address: 0x0020_0440
                }
            ),
            "unwritten KUSEG physical page must fail closed, got {err:?}"
        );

        // Negative control 2: a store over an already-executed KUSEG-aliased
        // boot-phys word keeps both generations, and admission refuses because
        // the generational banks alias resident boot physical memory.
        let mut overwrite_raw = raw.clone();
        put_u32(&mut overwrite_raw, 0x1040, 0x3c09_8000); // lui $t1, 0x8000
        put_u32(&mut overwrite_raw, 0x1044, 0xad20_0440); // sw  $zero, 0x0440($t1) (overwrites PA 0x440)
        put_u32(&mut overwrite_raw, 0x1048, 0x03e0_0008); // jr  $ra
        put_u32(&mut overwrite_raw, 0x104c, 0x0000_0000); // nop
        let overwrite_rom = normalize(&overwrite_raw).unwrap();
        let receipt = run_deterministic_boot_capture(
            &overwrite_rom,
            BootCaptureConfigV1::stop_at_first_launch(2_048),
        )
        .unwrap();
        let generations: Vec<(u32, u8)> = receipt
            .banks
            .iter()
            .map(|bank| (bank.generation, bank.bytes[0x40]))
            .collect();
        assert_eq!(generations, [(0, 0x3c), (1, 0x00)]);
        let mut facts = FactDb::new();
        seed_synthetic_boot_bank_facts(&mut facts);
        assert!(matches!(
            admit_boot_capture_receipt(&overwrite_rom, &mut facts, &receipt),
            Err(BootCaptureError::GenerationalBootPhysicalAlias { .. })
        ));
    }

    #[test]
    fn cfg_reachable_written_span_promoted_without_executing_and_excludes_stack_and_gap() {
        // Boot writes stack scratch at 0x807f_efe0, PI-DMAs Section 1 to 0x8020_0000
        // (containing an untaken `jal 0x8020_0100`), leaves [0x8020_0020, 0x8020_0100)
        // unwritten, PI-DMAs Section 2 to 0x8020_0100, and executes only Section 1.
        let mut raw = vec![0u8; 0x3000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, 0x8000_0400);

        // Section 1 at ROM 0x2000 -> RDRAM 0x8020_0000 (28 bytes):
        let sec1: &[u32] = &[
            0x2402_0001, // addiu $v0, $zero, 1
            0x1440_0003, // bne   $v0, $zero, +3 (skips jal 0x8020_0100 -> lands on jr $ra)
            0x0000_0000, // nop
            0x0c08_0040, // jal   0x8020_0100 (untaken during boot!)
            0x0000_0000, // nop
            0x03e0_0008, // jr    $ra
            0x0000_0000, // nop
        ];
        for (i, &w) in sec1.iter().enumerate() {
            put_u32(&mut raw, 0x2000 + i * 4, w);
        }
        // Section 2 at ROM 0x2100 -> RDRAM 0x8020_0100 (12 bytes, never executed at boot):
        let sec2: &[u32] = &[
            0x2402_0099, // addiu $v0, $zero, 0x99
            0x03e0_0008, // jr    $ra
            0x0000_0000, // nop
        ];
        for (i, &w) in sec2.iter().enumerate() {
            put_u32(&mut raw, 0x2100 + i * 4, w);
        }

        let sec1_len_m1 = (sec1.len() * 4 - 1) as u32;
        let sec2_len_m1 = (sec2.len() * 4 - 1) as u32;
        let boot_words: &[u32] = &[
            0x27bd_fff0,                 // addiu $sp, $sp, -16
            0xafbf_000c,                 // sw    $ra, 12($sp) (stack scratch: must NOT promote)
            0x3c08_a460,                 // lui   $t0, 0xa460 (PI)
            // PI DMA 1: ROM 0x2000 -> PA 0x0020_0000
            0x3c09_0020,                 // lui   $t1, 0x0020
            0xad09_0000,                 // sw    $t1, 0x00($t0)
            0x3c09_1000,                 // lui   $t1, 0x1000
            0x3529_2000,                 // ori   $t1, $t1, 0x2000
            0xad09_0004,                 // sw    $t1, 0x04($t0)
            0x2409_0000 | sec1_len_m1,   // addiu $t1, $zero, sec1_len - 1
            0xad09_000c,                 // sw    $t1, 0x0c($t0)
            // PI DMA 2: ROM 0x2100 -> PA 0x0020_0100 (leaving unwritten gap [0x20_001c, 0x20_0100))
            0x3c09_0020,                 // lui   $t1, 0x0020
            0x3529_0100,                 // ori   $t1, $t1, 0x0100
            0xad09_0000,                 // sw    $t1, 0x00($t0)
            0x3c09_1000,                 // lui   $t1, 0x1000
            0x3529_2100,                 // ori   $t1, $t1, 0x2100
            0xad09_0004,                 // sw    $t1, 0x04($t0)
            0x2409_0000 | sec2_len_m1,   // addiu $t1, $zero, sec2_len - 1
            0xad09_000c,                 // sw    $t1, 0x0c($t0)
            // Restore $ra and jump to Section 1
            0x8fbf_000c,                 // lw    $ra, 12($sp)
            0x27bd_0010,                 // addiu $sp, $sp, 16
            0x0808_0000,                 // j     0x8020_0000
            0x0000_0000,                 // nop
        ];
        for (i, &w) in boot_words.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + i * 4, w);
        }

        let rom = normalize(&raw).unwrap();
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(2_048),
        )
        .expect("gap-split CFG-reachable written bank must capture deterministically");

        assert_eq!(receipt.banks.len(), 2, "expected both Section 1 and Section 2 banks");
        assert_eq!(receipt.banks[0].bank, "boot_capture_80200000");
        assert_eq!(receipt.banks[0].va_start, 0x8020_0000);
        assert_eq!(receipt.banks[0].va_end, 0x8020_001c);
        assert_eq!(receipt.banks[1].bank, "boot_capture_80200100");
        assert_eq!(receipt.banks[1].va_start, 0x8020_0100);
        assert_eq!(receipt.banks[1].va_end, 0x8020_010c);
        assert_eq!(receipt.banks[1].seed_roots, vec![0x8020_0100]);

        let mut facts = FactDb::new();
        seed_synthetic_boot_bank_facts(&mut facts);
        admit_boot_capture_receipt(&rom, &mut facts, &receipt)
            .expect("both banks must admit and re-derive deterministically");

        let boot_start = BOOT_COPY_ROM_START as usize;
        let boot_bytes = &rom.bytes[boot_start..boot_start + 0x1000];
        let inputs = vec![
            MaterializedBankInput {
                bank: BOOT_BANK,
                va_start: 0x8000_0400,
                bytes: boot_bytes,
                seed_roots: &[0x8000_0400],
            },
            MaterializedBankInput {
                bank: &receipt.banks[0].bank,
                va_start: receipt.banks[0].va_start,
                bytes: &receipt.banks[0].bytes,
                seed_roots: &receipt.banks[0].seed_roots,
            },
            MaterializedBankInput {
                bank: &receipt.banks[1].bank,
                va_start: receipt.banks[1].va_start,
                bytes: &receipt.banks[1].bytes,
                seed_roots: &receipt.banks[1].seed_roots,
            },
        ];
        let composed = compose_materialized_banks_validated_v2_with_limits(
            &rom,
            &facts,
            &inputs,
            MultiBankCompositionLimits::default(),
        )
        .expect("multi-bank composition must succeed");
        let board = scoreboard(composed.snapshots());
        assert_eq!(
            board.unsupported, 0,
            "promoted Section 2 must close untaken jal 0x8020_0100 to zero unsupported"
        );
    }

    #[test]
    fn post_dma_pre_exec_rsp_launch_and_dpc_idle_counters_stop_cleanly() {
        // Boot reads DPC_CLOCK/BUFBUSY/PIPEBUSY/TMEM (must return 0 on idle RDP),
        // PI-DMAs a payload to 0x8020_0000, contains an untaken `jal 0x8020_0000`,
        // and then writes SP_MEM_ADDR (0xa404_0000) before ever jumping to 0x8020_0000.
        let mut raw = vec![0u8; 0x3000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, 0x8000_0400);
        put_u32(&mut raw, 0x2000, 0x2402_0055); // addiu $v0, $zero, 0x55
        put_u32(&mut raw, 0x2004, 0x03e0_0008); // jr    $ra
        put_u32(&mut raw, 0x2008, 0x0000_0000); // nop

        let boot_words: &[u32] = &[
            // Read DPC_CLOCK (0x10), DPC_BUFBUSY (0x14), DPC_PIPEBUSY (0x18), DPC_TMEM (0x1c)
            0x3c08_a410, // lui   $t0, 0xa410
            0x8d09_0010, // lw    $t1, 0x10($t0)
            0x8d0a_0014, // lw    $t2, 0x14($t0)
            0x012a_4825, // or    $t1, $t1, $t2
            0x8d0a_0018, // lw    $t2, 0x18($t0)
            0x012a_4825, // or    $t1, $t1, $t2
            0x8d0a_001c, // lw    $t2, 0x1c($t0)
            0x012a_4825, // or    $t1, $t1, $t2
            0x1520_000f, // bne   $t1, $zero, fail_return (index 8 -> 24: jr $ra if any counter != 0)
            0x0000_0000, // nop
            // PI DMA: ROM 0x2000..0x200c -> PA 0x0020_0000
            0x3c08_a460, // lui   $t0, 0xa460
            0x3c09_0020, // lui   $t1, 0x0020
            0xad09_0000, // sw    $t1, 0x00($t0)
            0x3c09_1000, // lui   $t1, 0x1000
            0x3529_2000, // ori   $t1, $t1, 0x2000
            0xad09_0004, // sw    $t1, 0x04($t0)
            0x2409_000b, // addiu $t1, $zero, 11
            0xad09_000c, // sw    $t1, 0x0c($t0)
            // Conditional untaken call to materialized 0x8020_0000 ($t2 == 0 skips to index 22),
            // then SP_MEM_ADDR launch:
            0x1140_0003, // beq   $t2, $zero, +3 (index 18 -> 22; fallthrough at 20 is CFG-reachable)
            0x0000_0000, // nop
            0x0c08_0000, // jal   0x8020_0000
            0x0000_0000, // nop
            0x3c08_a404, // lui   $t0, 0xa404
            0xad00_0000, // sw    $zero, 0($t0) (SP_MEM_ADDR launch)
            0x03e0_0008, // jr    $ra
            0x0000_0000, // nop
        ];
        for (i, &w) in boot_words.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + i * 4, w);
        }

        let rom = normalize(&raw).unwrap();
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(2_048),
        )
        .expect("post-DMA CFG-reachable bank before RSP launch must stop cleanly");
        assert_eq!(receipt.banks.len(), 1);
        assert_eq!(receipt.banks[0].bank, "boot_capture_80200000");
        assert_eq!(receipt.banks[0].seed_roots, vec![0x8020_0000]);

        // Negative control: pre-unpack SP_MEM_ADDR launch with ZERO materialized reachable code
        // must still fail loudly with ExecutionFault.
        let mut empty_launch = vec![0u8; 0x3000];
        put_u32(&mut empty_launch, 0x00, 0x8037_1240);
        put_u32(&mut empty_launch, 0x08, 0x8000_0400);
        put_u32(&mut empty_launch, 0x1000, 0x3c08_a404); // lui $t0, 0xa404
        put_u32(&mut empty_launch, 0x1004, 0xad00_0000); // sw  $zero, 0($t0)
        put_u32(&mut empty_launch, 0x1008, 0x03e0_0008); // jr  $ra
        put_u32(&mut empty_launch, 0x100c, 0x0000_0000); // nop
        let empty_rom = normalize(&empty_launch).unwrap();
        let err = run_deterministic_boot_capture(
            &empty_rom,
            BootCaptureConfigV1::stop_at_first_launch(2_048),
        )
        .unwrap_err();
        assert!(
            matches!(err, BootCaptureError::ExecutionFault { .. }),
            "pre-unpack RSP launch without materialized reachable code must fault loudly, got {err:?}"
        );
    }

    #[test]
    fn kseg1_boot_alias_captures_and_zero_filled_bss_target_is_not_promoted() {
        // 1. KSEG1 uncached hop (`0xa000_0420`) into IPL3 boot physical RDRAM (`PA 0x0420`)
        //    captures deterministically at VA `[0xa000_0400, 0xa000_1400)` without overlapping
        //    `boot`'s KSEG0 VA span `[0x8000_0400, 0x8000_1400)`.
        let mut raw = vec![0u8; 0x2000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, 0x8000_0400);
        put_u32(&mut raw, 0x1000, 0x3c08_a000); // lui  $t0, 0xa000
        put_u32(&mut raw, 0x1004, 0x3508_0420); // ori  $t0, $t0, 0x0420
        put_u32(&mut raw, 0x1008, 0x0100_0008); // jr   $t0
        put_u32(&mut raw, 0x100c, 0x0000_0000); // nop
        put_u32(&mut raw, 0x1020, 0x2402_0033); // addiu $v0, $zero, 0x33
        put_u32(&mut raw, 0x1024, 0x03e0_0008); // jr   $ra
        put_u32(&mut raw, 0x1028, 0x0000_0000); // nop

        let rom = normalize(&raw).unwrap();
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(2_048),
        )
        .expect("KSEG1 uncached alias of IPL3 boot physical RDRAM must capture cleanly");
        assert_eq!(receipt.banks.len(), 1);
        assert_eq!(receipt.banks[0].bank, "boot_capture_a0000400");
        assert_eq!(receipt.banks[0].va_start, 0xa000_0400);
        assert_eq!(receipt.banks[0].va_end, 0xa000_1400);
        assert_eq!(receipt.banks[0].physical_start, 0x0000_0400);
        assert_eq!(receipt.banks[0].seed_roots, vec![0xa000_0420]);

        let mut facts = FactDb::new();
        seed_synthetic_boot_bank_facts(&mut facts);
        admit_boot_capture_receipt(&rom, &mut facts, &receipt)
            .expect("KSEG1 boot-phys alias receipt must admit cleanly");

        // 2. Negative control: a CFG-reachable untaken `jal` into a guest-written all-zero
        //    BSS buffer at `0x8020_0000` must NOT be promoted as an executable code bank
        //    (whereas writing a real non-zero instruction there DOES promote).
        let mut bss_raw = vec![0u8; 0x2000];
        put_u32(&mut bss_raw, 0x00, 0x8037_1240);
        put_u32(&mut bss_raw, 0x08, 0x8000_0400);
        let bss_boot: &[u32] = &[
            0x3c08_8020, // lui   $t0, 0x8020
            0x2409_0000, // addiu $t1, $zero, 0
            0xad09_0000, // sw    $t1, 0($t0) (zero-fill BSS word 0)
            0xad00_0004, // sw    $zero, 4($t0)
            0xad00_0008, // sw    $zero, 8($t0)
            0x1120_0003, // beq   $t1, $zero, +3 (index 5 -> 9; fallthrough at 7 is CFG-reachable)
            0x0000_0000, // nop
            0x0c08_0000, // jal   0x8020_0000 (CFG-reachable target in zero-filled BSS)
            0x0000_0000, // nop
            0x03e0_0008, // jr    $ra
            0x0000_0000, // nop
        ];
        for (i, &w) in bss_boot.iter().enumerate() {
            put_u32(&mut bss_raw, 0x1000 + i * 4, w);
        }
        let bss_rom = normalize(&bss_raw).unwrap();
        let err = run_deterministic_boot_capture(
            &bss_rom,
            BootCaptureConfigV1::stop_at_first_launch(2_048),
        )
        .unwrap_err();
        assert!(
            matches!(err, BootCaptureError::NoCapturedBanks),
            "zero-filled BSS target must not be promoted as executable code, got {err:?}"
        );

        // Positive companion proving the exact same CFG path promotes when the written
        // target holds a real non-zero instruction (`jr $ra` + `nop`).
        let mut live_raw = bss_raw.clone();
        put_u32(&mut live_raw, 0x1004, 0x3c09_03e0); // lui   $t1, 0x03e0
        put_u32(&mut live_raw, 0x1008, 0x3529_0008); // ori   $t1, $t1, 0x0008 (jr $ra)
        put_u32(&mut live_raw, 0x100c, 0xad09_0000); // sw    $t1, 0($t0)
        put_u32(&mut live_raw, 0x1010, 0xad00_0004); // sw    $zero, 4($t0) (nop delay slot)
        put_u32(&mut live_raw, 0x1014, 0x1520_0003); // bne   $t1, $zero, +3 (skips jal at runtime)
        let live_rom = normalize(&live_raw).unwrap();
        let live_receipt = run_deterministic_boot_capture(
            &live_rom,
            BootCaptureConfigV1::stop_at_first_launch(2_048),
        )
        .expect("identical CFG path with non-zero instruction at target must promote");
        assert_eq!(live_receipt.banks.len(), 1);
        assert_eq!(live_receipt.banks[0].bank, "boot_capture_80200000");
    }

    #[test]
    fn zero_guard_prunes_only_the_private_call_in_a_closed_resident_image() {
        for (delay, unsupported) in [(0, 0), (0xae00_0440, 1), (0x2604_0440, 1)] {
            let rom = rom_with_boot_and_payload(
                &[
                    0x3c10_8000,
                    0x8e02_0440,
                    0x1040_0003,
                    delay,
                    0x0c08_0000,
                    0,
                    0x03e0_0008,
                    0,
                ],
                &[],
            );
            let mut facts = FactDb::new();
            seed_synthetic_boot_bank_facts(&mut facts);
            let composed = compose_materialized_banks_validated_v2_with_limits(
                &rom,
                &facts,
                &[MaterializedBankInput {
                    bank: BOOT_BANK,
                    va_start: 0x8000_0400,
                    bytes: &rom.bytes[0x1000..0x2000],
                    seed_roots: &[0x8000_0400],
                }],
                MultiBankCompositionLimits::default(),
            )
            .unwrap();
            assert_eq!(scoreboard(composed.snapshots()).unsupported, unsupported);
        }
    }

    #[test]
    fn vector_save_replay_refuses_an_unrelated_store_even_with_identical_bytes() {
        let make = |extra_store| {
            let mut boot = vec![
                0x3c0a_8000,
                0x354a_0180,
                0x3c0e_3c1a,
                0x35ce_8000,
                0xad4e_0000,
                0x3c0e_375a,
                0x35ce_0900,
                0xad4e_0004,
                0x3c0e_0340,
                0x35ce_0008,
                0xad4e_0008,
                0xad40_000c,
                0xad40_0010,
                0x3c08_8000,
                0x3508_07ec,
                0x3c09_8000,
                0x3529_0800,
                0x252b_0000,
                extra_store,
                0x8d4c_0000,
                0x8d0d_0000,
                0x2508_0004,
                0xad2c_0000,
                0x2529_0004,
                0xad4d_0000,
                0x150b_fff9,
                0x254a_0004,
                0x1080_0003, // The direct edge is cold. Only the PI interrupt enters the hook.
                0,
                0x0800_0200,
                0,
            ];
            // Enable MI_INTR_PI and Status.IE | IM2, then interrupt a resident loop.
            boot.extend([
                0x3c08_a430,
                0x3409_0200,
                0xad09_000c,
                0x3c08_3400,
                0x3508_0401,
                0x4088_6000,
            ]);
            boot.extend(pi_transfer(0x0020_0000, 0x1000_2000, 16, PI_WR_LEN));
            boot.extend([0x1000_ffff, 0]);
            boot.resize(0xfb, 0);
            boot.extend([0x3c1a_8000, 0x375a_0800, 0, 0x0340_0008, 0]);
            boot.extend([0, 0, 0, 0, 0, 0x3c1a_8000, 0x375a_0194, 0x0340_0008, 0]);
            boot.resize(0x140, 0);
            // The original handler clears the PI interrupt and resumes via EPC.
            boot.extend([0x3c1a_a460, 0x341b_0002, 0xaf5b_0010, 0x4200_0018]);
            rom_with_boot_and_payload(&boot, &[])
        };
        for (store, allowed) in [(0, true), (0xad20_0000, false)] {
            let rom = make(store);
            let receipt = run_deterministic_boot_capture(
                &rom,
                BootCaptureConfigV1::stop_at_first_launch(256),
            )
            .unwrap();
            let mut facts = FactDb::new();
            seed_synthetic_boot_bank_facts(&mut facts);
            let result = admit_boot_capture_receipt_reconciled(&rom, &mut facts, &receipt);
            if allowed {
                let admission = result.unwrap();
                assert_eq!(admission.boot_executed_max_pa, Some(0x90c));
                assert!(admission.admitted_banks.is_empty());
                let composed = compose_materialized_banks_validated_v2_with_limits(
                    &rom,
                    &facts,
                    &[MaterializedBankInput {
                        bank: BOOT_BANK,
                        va_start: 0x8000_0400,
                        bytes: &rom.bytes[0x1000..0x2000],
                        seed_roots: &[0x8000_0400],
                    }],
                    MultiBankCompositionLimits::default(),
                )
                .unwrap();
                assert!(classified_destinations(composed.snapshots())
                    .iter()
                    .any(|d| {
                        d.va == 0x8000_0800
                            && d.class() == crate::closure::DestinationClass::DynamicMips
                    }));
                let pack = emit_validated_block_pack_v2(&composed, 0, &rom).unwrap();
                assert!(!pack.banks[0].blocks.is_empty());
                assert!(pack.banks[0]
                    .blocks
                    .iter()
                    .all(|b| b.end_va <= 0x8000_0800 || b.start_va >= 0x8000_0814));
            } else {
                assert!(
                    matches!(
                        result,
                        Err(BootCaptureError::GenerationalBootPhysicalAlias { .. })
                    ),
                    "{result:?}"
                );
            }
        }
    }

    #[test]
    fn captured_external_root_preserves_unexecuted_function_but_not_packed_data() {
        let mut boot = pi_transfer(0x0020_0000, 0x1000_2000, 48, PI_WR_LEN);
        // The taken path executes only the first function in the captured slot.
        boot.extend([0x1080_0005, 0, 0x0c08_0004, 0, 0x0c08_0008, 0]);
        boot.extend(ENTER_PAYLOAD);
        let payload = [
            0x2402_0001,
            0x03e0_0008,
            0,
            0,
            0x27bd_fff0,
            0x03e0_0008,
            0x27bd_0010,
            0,
            0x0064_0000,
            0x0c0c_0000,
            0,
            0,
        ];
        let rom = rom_with_boot_and_payload(&boot, &payload);
        let receipt =
            run_deterministic_boot_capture(&rom, BootCaptureConfigV1::stop_at_first_launch(256))
                .unwrap();
        assert_eq!(receipt.banks.len(), 1);
        let bank = &receipt.banks[0];
        assert!(bank.va_end > 0x8020_0020);
        assert_eq!(bank.seed_roots, [0x8020_0000, 0x8020_0010]);

        let mut facts = FactDb::new();
        seed_synthetic_boot_bank_facts(&mut facts);
        admit_boot_capture_receipt(&rom, &mut facts, &receipt).unwrap();
        let composed = compose_materialized_banks_validated_v2_with_limits(
            &rom,
            &facts,
            &[
                MaterializedBankInput {
                    bank: BOOT_BANK,
                    va_start: 0x8000_0400,
                    bytes: &rom.bytes[0x1000..0x2000],
                    seed_roots: &[0x8000_0400],
                },
                MaterializedBankInput {
                    bank: &bank.bank,
                    va_start: bank.va_start,
                    bytes: &bank.bytes,
                    seed_roots: &bank.seed_roots,
                },
            ],
            MultiBankCompositionLimits::default(),
        )
        .unwrap();
        assert_eq!(scoreboard(composed.snapshots()).unsupported, 0);
        let pack = emit_validated_block_pack_v2(&composed, 1, &rom).unwrap();
        let blocks = &pack.banks[0].blocks;
        assert!(blocks.iter().any(|b| b.start_va == 0x8020_0010));
        assert!(blocks.iter().all(|b| b.end_va <= 0x8020_0020));
    }

    #[test]
    fn captured_external_root_requires_canonical_code_until_first_transfer() {
        let plausible = |words: &[u32]| {
            let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_be_bytes()).collect();
            promoted_target_has_nonzero_valid_code(0, &bytes, 0)
        };
        let ret = 0x03e0_0008;
        let reserved_shift = 0x0064_0000;
        assert!(!plausible(&[
            0,
            0x0022_0032,
            reserved_shift,
            0x0c00_0001,
            0
        ]));
        assert!(!plausible(&[0, 0, 0x0043_002c, reserved_shift, ret, 0]));
        assert!(!plausible(&[ret, reserved_shift]));
        assert!(plausible(&[
            0,
            0x27bd_fff0,
            ret,
            0x27bd_0010,
            reserved_shift
        ]));
        assert!(plausible(&[0x0022_0032, ret, 0]));
        assert!(plausible(&[0x2442_0001; 20]));
    }

    #[test]
    fn step2_promotion_follows_value_set_resolved_indirect_call_across_rounds() {
        // Boot PI-DMAs Bank A (0x8020_0000) and Bank B (0x8020_0200) with an unwritten gap,
        // never executes either during boot, and reaches Bank A via an untaken value-set-resolved
        // `lui + ori + jalr $t9`. Bank A in turn reaches Bank B via a second untaken
        // value-set-resolved `lui + ori + jalr $t9`, exercising batched multi-round Step-2 closure.
        let mut raw = vec![0u8; 0x3000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, 0x8000_0400);

        let bank_a: &[u32] = &[
            0x2402_0001, // addiu $v0, $zero, 1
            0x1080_0005, // beq   $a0, $zero, +5 (index 1 -> 7: jr $ra; $a0 is statically unknown)
            0x0000_0000, // nop
            0x3c19_8020, // lui   $t9, 0x8020
            0x3739_0200, // ori   $t9, $t9, 0x0200
            0x0320_f809, // jalr  $ra, $t9 -> 0x8020_0200 (untaken value-set-resolved call)
            0x0000_0000, // nop
            0x03e0_0008, // jr    $ra
            0x0000_0000, // nop
        ];
        for (i, &w) in bank_a.iter().enumerate() {
            put_u32(&mut raw, 0x2000 + i * 4, w);
        }
        let bank_b: &[u32] = &[
            0x2402_0077, // addiu $v0, $zero, 0x77
            0x03e0_0008, // jr    $ra
            0x0000_0000, // nop
        ];
        for (i, &w) in bank_b.iter().enumerate() {
            put_u32(&mut raw, 0x2200 + i * 4, w);
        }

        let bank_a_len_m1 = (bank_a.len() * 4 - 1) as u32;
        let bank_b_len_m1 = (bank_b.len() * 4 - 1) as u32;
        let boot_words: &[u32] = &[
            0x3c08_a460,               // lui   $t0, 0xa460 (PI)
            // PI DMA Bank A -> PA 0x0020_0000
            0x3c09_0020,               // lui   $t1, 0x0020
            0xad09_0000,               // sw    $t1, 0x00($t0)
            0x3c09_1000,               // lui   $t1, 0x1000
            0x3529_2000,               // ori   $t1, $t1, 0x2000
            0xad09_0004,               // sw    $t1, 0x04($t0)
            0x2409_0000 | bank_a_len_m1, // addiu $t1, $zero, bank_a_len - 1
            0xad09_000c,               // sw    $t1, 0x0c($t0)
            // PI DMA Bank B -> PA 0x0020_0200
            0x3c09_0020,               // lui   $t1, 0x0020
            0x3529_0200,               // ori   $t1, $t1, 0x0200
            0xad09_0000,               // sw    $t1, 0x00($t0)
            0x3c09_1000,               // lui   $t1, 0x1000
            0x3529_2200,               // ori   $t1, $t1, 0x2200
            0xad09_0004,               // sw    $t1, 0x04($t0)
            0x2409_0000 | bank_b_len_m1, // addiu $t1, $zero, bank_b_len - 1
            0xad09_000c,               // sw    $t1, 0x0c($t0)
            // Conditional untaken value-set-resolved indirect call to Bank A ($a0 == 0 skips at
            // runtime, while remaining statically unknown for value-set analysis)
            0x1080_0005,               // beq   $a0, $zero, +5 (index 16 -> 22: jr $ra)
            0x0000_0000,               // nop
            0x3c19_8020,               // lui   $t9, 0x8020
            0x3739_0000,               // ori   $t9, $t9, 0x0000
            0x0320_f809,               // jalr  $ra, $t9 -> 0x8020_0000
            0x0000_0000,               // nop
            0x03e0_0008,               // jr    $ra
            0x0000_0000,               // nop
        ];
        for (i, &w) in boot_words.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + i * 4, w);
        }

        let rom = normalize(&raw).unwrap();
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(2_048),
        )
        .expect("multi-round value-set-resolved indirect targets must promote deterministically");

        assert_eq!(receipt.banks.len(), 2, "expected both Bank A and Bank B");
        assert_eq!(receipt.banks[0].bank, "boot_capture_80200000");
        assert_eq!(receipt.banks[0].va_start, 0x8020_0000);
        assert_eq!(receipt.banks[0].va_end, 0x8020_0024);
        assert_eq!(receipt.banks[0].seed_roots, vec![0x8020_0000]);
        assert_eq!(receipt.banks[1].bank, "boot_capture_80200200");
        assert_eq!(receipt.banks[1].va_start, 0x8020_0200);
        assert_eq!(receipt.banks[1].va_end, 0x8020_020c);
        assert_eq!(receipt.banks[1].seed_roots, vec![0x8020_0200]);

        let mut facts = FactDb::new();
        seed_synthetic_boot_bank_facts(&mut facts);
        admit_boot_capture_receipt(&rom, &mut facts, &receipt)
            .expect("promoted indirect-call banks must admit and re-derive");

        let boot_start = BOOT_COPY_ROM_START as usize;
        let boot_bytes = &rom.bytes[boot_start..boot_start + 0x1000];
        let inputs = vec![
            MaterializedBankInput {
                bank: BOOT_BANK,
                va_start: 0x8000_0400,
                bytes: boot_bytes,
                seed_roots: &[0x8000_0400],
            },
            MaterializedBankInput {
                bank: &receipt.banks[0].bank,
                va_start: receipt.banks[0].va_start,
                bytes: &receipt.banks[0].bytes,
                seed_roots: &receipt.banks[0].seed_roots,
            },
            MaterializedBankInput {
                bank: &receipt.banks[1].bank,
                va_start: receipt.banks[1].va_start,
                bytes: &receipt.banks[1].bytes,
                seed_roots: &receipt.banks[1].seed_roots,
            },
        ];
        let composed = compose_materialized_banks_validated_v2_with_limits(
            &rom,
            &facts,
            &inputs,
            MultiBankCompositionLimits::default(),
        )
        .expect("multi-bank composition must succeed");
        assert_eq!(
            scoreboard(composed.snapshots()).unsupported,
            0,
            "value-set-promoted Bank A and Bank B must discharge both indirect calls"
        );
    }

    /// Boot words that load an `OSTask` header of `task_type` into DMEM, enable
    /// SP interrupt-on-break, and launch the task (`SP_STATUS` clear HALT|BROKE).
    fn rsp_task_launch_prefix(task_type: u32) -> Vec<u32> {
        vec![
            0x3c08_a400,               // lui   $t0, 0xa400
            0x3409_0000 | task_type,   // ori   $t1, $zero, task_type
            0xad09_0fc0,               // sw    $t1, 0x0fc0($t0) (OSTask.type)
            0x3c0a_a404,               // lui   $t2, 0xa404
            0x3409_0100,               // ori   $t1, $zero, 0x100 (set INTR_ON_BREAK)
            0xad49_0010,               // sw    $t1, 0x10($t2)
            0x3409_0005,               // ori   $t1, $zero, 0x5 (clear HALT|BROKE: launch)
            0xad49_0010,               // sw    $t1, 0x10($t2)
        ]
    }

    fn rom_with_boot_and_payload(boot_words: &[u32], payload_words: &[u32]) -> NormalizedRom {
        let mut raw = vec![0u8; 0x3000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, 0x8000_0400);
        for (i, &w) in boot_words.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + i * 4, w);
        }
        for (i, &w) in payload_words.iter().enumerate() {
            put_u32(&mut raw, 0x2000 + i * 4, w);
        }
        normalize(&raw).unwrap()
    }

    #[test]
    fn analog_menu_releases_the_stick_before_each_confirmation() {
        let pad = |field| BootInputScheduleV1::AnalogMenuV1.port0_read_data_response(field);
        let idle = [0; 4];
        let confirm = [0x80, 0, 0, 0];
        let down = [0, 0, 0, 0xb0];
        assert!((0..60).all(|f| pad(f) == idle));
        let mut field = 60;
        let mut slot = |response| {
            for phase in 0..24 {
                assert_eq!(pad(field), if phase < 8 { response } else { idle });
                field += 1;
            }
        };
        for _ in 0..204 {
            slot([0x10, 0, 0, 0]);
            slot(confirm);
        }
        for _ in 0..56 {
            slot(idle);
        }
        for _ in 0..2 {
            for depth in [0, 4, 4, 3, 2, 1] {
                for _ in 0..depth {
                    slot(down);
                }
                slot(confirm);
                for _ in 0..4 {
                    slot(idle);
                }
            }
        }
    }

    #[test]
    fn async_graphics_allocator_result_controls_pi_destination_and_reuse() {
        let config = BootCaptureConfigV1 {
            instruction_budget: 4096,
            ..BOOT_CAPTURE_ANALOG_LADDER_V2[0]
        };
        // The guest uses the returned pointer for both the PI destination
        // and the indirect call. A null result skips both.
        let load = |ptr: u32, payload| {
            let mut words = vec![
                0x3c02_0000 | (ptr >> 16), // lui v0, allocation
                0x1040_000b,               // beq v0, zero, skip
                0,
            ];
            let mut body = load_and_call(payload);
            body[1] = 0x0040_4825; // or t1, v0, zero
            body[8] = 0x0040_f809; // jalr v0
            words.extend(body);
            words
        };
        let null = slot_rom(&[load(0, 0)]);
        assert_eq!(
            run_deterministic_boot_capture(&null, config),
            Err(BootCaptureError::NoCapturedBanks)
        );
        let moved = slot_rom(&[load(SLOT + 0x10000, 0)]);
        let receipt = run_deterministic_boot_capture(&moved, config).unwrap();
        assert_eq!(receipt.banks[0].seed_roots, [SLOT + 0x10000]);
        assert!(rederive_boot_capture_physical_span_v1(&moved, config, 0x0020_0000, 12, 0).is_err());
        let free = vec![0x3c08_a020, 0xad00_0000, 0xad00_0004, 0xad00_0008];
        let reused = slot_rom(&[load(SLOT, 0), free, load(SLOT, 1)]);
        let receipt = run_deterministic_boot_capture(&reused, config).unwrap();
        assert_eq!(receipt.banks.len(), 2);
        assert_eq!(receipt.superseded_banks, 1);
        assert_eq!(admit(&reused, &receipt), Ok(2));
        let mut stale = receipt.clone();
        stale.banks[1].bytes.clone_from(&receipt.banks[0].bytes);
        stale.banks[1]
            .bytes_sha256
            .clone_from(&receipt.banks[0].bytes_sha256);
        assert!(matches!(
            admit(&reused, &stale),
            Err(BootCaptureError::RederivationMismatch { .. })
        ));
    }

    #[test]
    fn async_graphics_masked_dp_latches_after_early_ack_and_delivers_on_unmask() {
        let mut boot = install_exception_handler(&[
            0x3c1a_a430,
            0x341b_0800,
            0xaf5b_0000, // acknowledge DP
            0x3410_0001, // record delivery in s0
            ERET,
        ]);
        boot.extend(rsp_task_launch_prefix(1));
        boot.extend([0; 150]);
        boot.extend([
            0x3c0c_a430,
            0x8d8d_0008, // t5 = MI_INTR
            0x340e_0001,
            0x11ae_0003,
            0, // SP alone
            0x03e0_0008,
            0,
            0x3409_0008,
            0xad49_0010, // acknowledge SP
            0x3409_0800,
            0xad89_0000, // early DP acknowledgement
        ]);
        boot.extend([0; 150]);
        boot.extend([
            0x8d8d_0008,
            0x340e_0020,
            0x11ae_0003,
            0, // masked DP alone
            0x03e0_0008,
            0,
        ]);
        boot.extend(enable_rcp_interrupt(0x0800));
        boot.extend([0x1200_ffff, 0]); // wait for receiver
        boot.extend(load_slot_payload_and_return());
        let rom = rom_with_boot_and_payload(&boot, &SLOT_PAYLOAD);
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1 {
                instruction_budget: 4096,
                ..BOOT_CAPTURE_ANALOG_LADDER_V2[0]
            },
        )
        .unwrap();
        assert_eq!(receipt.banks[0].seed_roots, [SLOT]);
    }

    #[test]
    fn async_graphics_preempting_dp_receiver_clears_published_busy_word() {
        let mut boot = install_exception_handler(&[
            0x3c1a_a430, // lui k0, MI
            0x341b_0800, // ori k1, zero, CLR_DP_INTR
            0xaf5b_0000, // sw k1, MI_MODE(k0)
            0xae00_0000, // sw zero, busy(s0)
            ERET,
        ]);
        boot.extend([0x3c10_8010, 0x3411_0001]); // s0 = busy pointer, s1 = 1
        boot.extend(enable_rcp_interrupt(0x0800)); // only DP may preempt
        boot.extend(rsp_task_launch_prefix(1));
        boot.extend([
            0xae11_0000, // sw s1, busy(s0)
            0x8e08_0000, // lw t0, busy(s0)
            0x1500_fffe, // bne t0, zero, wait
            0,
        ]);
        boot.extend(load_slot_payload_and_return());
        let rom = rom_with_boot_and_payload(&boot, &SLOT_PAYLOAD);
        let legacy = BootCaptureConfigV1::complete_modeled_tasks(4096);
        assert!(matches!(
            run_deterministic_boot_capture(&rom, legacy),
            Err(BootCaptureError::NoCapturedBanks)
        ));
        let config = BootCaptureConfigV1 {
            rsp_launch_policy: RspLaunchPolicyV1::AsyncGraphicsV1,
            ..legacy
        };
        let receipt = run_deterministic_boot_capture(&rom, config).unwrap();
        assert_eq!(receipt.schema, BOOT_CAPTURE_RECEIPT_SCHEMA_V2);
        assert!(receipt.requires_guarded_catalog_admission());
        assert_eq!(receipt.banks[0].seed_roots, [SLOT]);
        let mut facts = FactDb::new();
        seed_synthetic_boot_bank_facts(&mut facts);
        let admitted = admit_boot_capture_receipt(&rom, &mut facts, &receipt).unwrap();
        assert_eq!(admitted.len(), 1);
        let evaluate = |evaluator| {
            evaluate_materialized_image_with_cache_v1(
                &rom,
                &facts,
                &admitted[0].source,
                evaluator,
                MaterializedImageLimitsV1::default(),
                None,
            )
        };
        assert!(evaluate(&admitted[0].evaluator).is_ok());
        let invalid_v1 = MaterializationEvaluatorV1::DeterministicBootCaptureV1 {
            instruction_budget: config.instruction_budget,
            rsp_launch_policy: config.rsp_launch_policy,
            physical_start: 0x0020_0000,
            byte_len: 12,
            generation: 0,
        };
        assert!(evaluate(&invalid_v1).is_err());
        let mut forged = receipt.clone();
        forged.schema = BOOT_CAPTURE_RECEIPT_SCHEMA_V1.into();
        assert!(matches!(
            validate_boot_capture_receipt(&forged, &rom),
            Err(BootCaptureError::InconsistentInputScheduleSchema { .. })
        ));
        forged.rsp_launch_policy = legacy.rsp_launch_policy;
        assert!(matches!(
            admit(&rom, &forged),
            Err(BootCaptureError::NoCapturedBanks)
        ));
    }

    #[test]
    fn rsp_model_completes_graphics_task_and_capture_reaches_post_frame_code() {
        // After the modeled task, SP_STATUS must read HALT|BROKE|TASKDONE and
        // MI_INTR must hold SP|DP; otherwise boot returns with no bank.
        let mut boot = rsp_task_launch_prefix(1);
        boot.extend_from_slice(&[
            0x8d4b_0010, // lw    $t3, 0x10($t2) (SP_STATUS)
            0x316b_0203, // andi  $t3, $t3, 0x203
            0x340e_0203, // ori   $t6, $zero, 0x203
            0x156e_0012, // bne   $t3, $t6, fail
            0x0000_0000, // nop
            0x3c0c_a430, // lui   $t4, 0xa430
            0x8d8d_0008, // lw    $t5, 0x8($t4) (MI_INTR)
            0x31ad_0021, // andi  $t5, $t5, 0x21
            0x340e_0021, // ori   $t6, $zero, 0x21
            0x15ae_000c, // bne   $t5, $t6, fail
            0x0000_0000, // nop
            // PI DMA ROM 0x2000..0x200c -> PA 0x0020_0000, then enter it.
            0x3c08_a460, 0x3c09_0020, 0xad09_0000, 0x3c09_1000, 0x3529_2000, 0xad09_0004,
            0x2409_000b, 0xad09_000c, 0x3c08_8020, 0x0100_0008, 0x0000_0000,
            0x03e0_0008, // fail: jr $ra
            0x0000_0000, // nop
        ]);
        let payload = [0x2402_0001, 0x03e0_0008, 0x0000_0000];
        let rom = rom_with_boot_and_payload(&boot, &payload);
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::complete_modeled_tasks(4_096),
        )
        .expect("graphics task completion must let capture reach post-frame code");
        assert_eq!(receipt.rsp_launch_policy, RspLaunchPolicyV1::CompleteModeledTasks);
        assert_eq!(receipt.rsp_modeled_tasks, 1);
        assert_eq!(receipt.banks.len(), 1);
        assert_eq!(receipt.banks[0].bank, "boot_capture_80200000");
        let json = serde_json::to_string(&receipt).unwrap();
        assert!(json.contains("\"rsp_modeled_tasks\":1"));
        assert!(json.contains("\"rsp_launch_policy\":\"complete_modeled_tasks\""));

        // The same ROM under StopAtFirstLaunch faults at the launch (nothing
        // outside `boot` has materialized yet), and the ladder falls through to
        // the RSP model.
        let stop = run_deterministic_boot_capture(&rom, BootCaptureConfigV1::stop_at_first_launch(4_096))
            .unwrap_err();
        assert!(matches!(stop, BootCaptureError::ExecutionFault { .. }), "got {stop:?}");
        let laddered = run_boot_capture_ladder(
            &rom,
            &[
                BootCaptureConfigV1::stop_at_first_launch(4_096),
                BootCaptureConfigV1::complete_modeled_tasks(4_096),
            ],
        )
        .unwrap();
        assert_eq!(laddered, receipt);

        // A stop-policy receipt may not claim modeled tasks.
        let mut forged = receipt.clone();
        forged.rsp_launch_policy = RspLaunchPolicyV1::StopAtFirstLaunch;
        assert_eq!(
            validate_boot_capture_receipt(&forged, &rom),
            Err(BootCaptureError::InconsistentRspModelAccounting {
                policy: RspLaunchPolicyV1::StopAtFirstLaunch,
                rsp_modeled_tasks: 1,
            })
        );

        // Admission replays under the receipt's own policy.
        let mut facts = FactDb::new();
        seed_synthetic_boot_bank_facts(&mut facts);
        let admitted = admit_boot_capture_receipt(&rom, &mut facts, &receipt)
            .expect("modeled receipt must replay and admit");
        assert_eq!(admitted.len(), 1);
    }

    #[test]
    fn cpu_initiated_sp_dma_round_trips_and_loads_the_task_header() {
        // CPU writes a routine into DMEM 0x100, SP_WR_LEN copies it to RDRAM
        // 0x0020_0000, the OSTask header reaches DMEM 0x0fc0 through SP_RD_LEN
        // (as osSpTaskLoad does), the task launches, and boot jumps to the copy.
        let boot = [
            0x3c08_a400, // lui   $t0, 0xa400
            0x3c09_2402, // lui   $t1, 0x2402
            0x3529_0001, // ori   $t1, $t1, 0x0001 (addiu $v0, $zero, 1)
            0xad09_0100, // sw    $t1, 0x100($t0)
            0x3c09_03e0, // lui   $t1, 0x03e0
            0x3529_0008, // ori   $t1, $t1, 0x0008 (jr $ra)
            0xad09_0104, // sw    $t1, 0x104($t0)
            0xad00_0108, // sw    $zero, 0x108($t0)
            0xad00_010c, // sw    $zero, 0x10c($t0)
            0x3c0b_a404, // lui   $t3, 0xa404
            0x3409_0100, // ori   $t1, $zero, 0x100
            0xad69_0000, // sw    $t1, 0($t3) (SP_MEM_ADDR)
            0x3c09_0020, // lui   $t1, 0x0020
            0xad69_0004, // sw    $t1, 4($t3) (SP_DRAM_ADDR)
            0x3409_000f, // ori   $t1, $zero, 0xf
            0xad69_000c, // sw    $t1, 0xc($t3) (SP_WR_LEN: 16 bytes DMEM -> RDRAM)
            0x3c0a_8030, // lui   $t2, 0x8030
            0x3409_0001, // ori   $t1, $zero, 1 (M_GFXTASK)
            0xad49_0000, // sw    $t1, 0($t2)
            0xad40_0004, // sw    $zero, 4($t2)
            0x3409_0fc0, // ori   $t1, $zero, 0xfc0
            0xad69_0000, // sw    $t1, 0($t3) (SP_MEM_ADDR)
            0x3c09_0030, // lui   $t1, 0x0030
            0xad69_0004, // sw    $t1, 4($t3) (SP_DRAM_ADDR)
            0x3409_0007, // ori   $t1, $zero, 7
            0xad69_0008, // sw    $t1, 8($t3) (SP_RD_LEN: OSTask.type -> DMEM 0x0fc0)
            0x3409_0005, // ori   $t1, $zero, 5
            0xad69_0010, // sw    $t1, 0x10($t3) (launch)
            0x3c08_8020, // lui   $t0, 0x8020
            0x0100_0008, // jr    $t0
            0x0000_0000, // nop
        ];
        let rom = rom_with_boot_and_payload(&boot, &[]);
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::complete_modeled_tasks(4_096),
        )
        .expect("SP DMA round trip must capture the copied routine");
        assert_eq!(receipt.rsp_modeled_tasks, 1);
        assert_eq!(receipt.banks.len(), 1);
        assert_eq!(receipt.banks[0].bank, "boot_capture_80200000");
        assert_eq!(
            receipt.banks[0].bytes[..12],
            [0x24, 0x02, 0x00, 0x01, 0x03, 0xe0, 0x00, 0x08, 0, 0, 0, 0]
        );

        // Reusing the SP DMA address registers without rewriting them is refused.
        let mut stale = boot[..16].to_vec();
        stale.extend_from_slice(&[
            0x3409_000f, // ori $t1, $zero, 0xf
            0xad69_000c, // sw  $t1, 0xc($t3) (second SP_WR_LEN, stale addresses)
            0x03e0_0008, // jr  $ra
            0x0000_0000, // nop
        ]);
        let err = run_deterministic_boot_capture(
            &rom_with_boot_and_payload(&stale, &[]),
            BootCaptureConfigV1::complete_modeled_tasks(4_096),
        )
        .unwrap_err();
        assert!(
            matches!(&err, BootCaptureError::RspTaskModelRefused { detail, .. } if detail.contains("without rewriting")),
            "got {err:?}"
        );
    }

    #[test]
    fn rsp_written_code_and_unmodeled_tasks_fail_closed() {
        // (1) On hardware a graphics task's microcode could DMA code to
        //     0x8030_0000. The model writes nothing there, so jumping to it
        //     must hit the unwritten-RDRAM fault, never execute zeros.
        let mut boot = rsp_task_launch_prefix(1);
        boot.extend_from_slice(&[
            0x3c08_8030, // lui $t0, 0x8030
            0x0100_0008, // jr  $t0
            0x0000_0000, // nop
        ]);
        let err = run_deterministic_boot_capture(
            &rom_with_boot_and_payload(&boot, &[]),
            BootCaptureConfigV1::complete_modeled_tasks(1_024),
        )
        .unwrap_err();
        assert_eq!(
            err,
            BootCaptureError::ExecutedUnwrittenRdram {
                pc: 0x8030_0000,
                physical_address: 0x0030_0000,
            }
        );

        // (2) CPU-initiated SP->RDRAM DMA of scratchpad the task produced.
        let mut boot = rsp_task_launch_prefix(2);
        boot.extend_from_slice(&[
            0xad40_0000, // sw  $zero, 0($t2) (SP_MEM_ADDR = DMEM 0)
            0x3c09_0030, // lui $t1, 0x0030
            0xad49_0004, // sw  $t1, 4($t2) (SP_DRAM_ADDR)
            0x3409_0007, // ori $t1, $zero, 7
            0xad49_000c, // sw  $t1, 0xc($t2) (SP_WR_LEN)
            0x03e0_0008, // jr  $ra
            0x0000_0000, // nop
        ]);
        let err = run_deterministic_boot_capture(
            &rom_with_boot_and_payload(&boot, &[]),
            BootCaptureConfigV1::complete_modeled_tasks(1_024),
        )
        .unwrap_err();
        assert!(
            matches!(&err, BootCaptureError::RspTaskModelRefused { detail, .. } if detail.contains("unknown SP memory")),
            "got {err:?}"
        );

        // (3) Task types other than graphics/audio are refused at launch.
        let mut boot = rsp_task_launch_prefix(4);
        boot.extend_from_slice(&[0x03e0_0008, 0x0000_0000]);
        let err = run_deterministic_boot_capture(
            &rom_with_boot_and_payload(&boot, &[]),
            BootCaptureConfigV1::complete_modeled_tasks(1_024),
        )
        .unwrap_err();
        assert!(
            matches!(&err, BootCaptureError::RspTaskModelRefused { pc: 0x8000_041c, detail } if detail.contains("type 4")),
            "got {err:?}"
        );
    }

    #[test]
    fn dpc_status_reports_cbuf_ready_in_both_policies_and_unblocks_post_task_poll() {
        let make_poll_rom = |launch_task: bool, poll_mask: u16| {
            let mut boot = if launch_task {
                rsp_task_launch_prefix(1)
            } else {
                Vec::new()
            };
            boot.extend_from_slice(&[
                0x3c08_a410,                              // lui   $t0, 0xa410
                0x8d09_000c,                              // lw    $t1, 0x0c($t0) (DPC_STATUS)
                0x3129_0000 | u32::from(poll_mask),       // andi  $t1, $t1, poll_mask
                0x1120_fffd,                              // beq   $t1, $zero, -3 (spin on lw)
                0x0000_0000,                              // nop
                // PI DMA ROM 0x2000..0x200c -> PA 0x0020_0000, then enter it.
                0x3c08_a460, 0x3c09_0020, 0xad09_0000, 0x3c09_1000, 0x3529_2000, 0xad09_0004,
                0x2409_000b, 0xad09_000c, 0x3c08_8020, 0x0100_0008, 0x0000_0000,
            ]);
            let payload = [0x2402_0001, 0x03e0_0008, 0x0000_0000];
            rom_with_boot_and_payload(&boot, &payload)
        };

        // Polling DPC_STATUS_CBUF_READY (0x80) exits immediately under both policies.
        let stop_receipt = run_deterministic_boot_capture(
            &make_poll_rom(false, 0x0080),
            BootCaptureConfigV1::stop_at_first_launch(256),
        )
        .expect("DPC_STATUS must report CBUF_READY under StopAtFirstLaunch");
        assert_eq!(stop_receipt.banks.len(), 1);
        assert_eq!(stop_receipt.banks[0].bank, "boot_capture_80200000");
        assert_eq!(stop_receipt.rsp_modeled_tasks, 0);

        let modeled_receipt = run_deterministic_boot_capture(
            &make_poll_rom(true, 0x0080),
            BootCaptureConfigV1::complete_modeled_tasks(256),
        )
        .expect("DPC_STATUS must report CBUF_READY after a modeled graphics task");
        assert_eq!(modeled_receipt.banks.len(), 1);
        assert_eq!(modeled_receipt.banks[0].bank, "boot_capture_80200000");
        assert_eq!(modeled_receipt.rsp_modeled_tasks, 1);

        // Negative controls: polling an unset bit (DPC_STATUS_CMD_BUSY = 0x40)
        // spins until budget expiry with no captured banks in both policies.
        assert_eq!(
            run_deterministic_boot_capture(
                &make_poll_rom(false, 0x0040),
                BootCaptureConfigV1::stop_at_first_launch(256),
            ),
            Err(BootCaptureError::NoCapturedBanks)
        );
        assert_eq!(
            run_deterministic_boot_capture(
                &make_poll_rom(true, 0x0040),
                BootCaptureConfigV1::complete_modeled_tasks(256),
            ),
            Err(BootCaptureError::NoCapturedBanks)
        );
    }

    #[test]
    fn modeled_policy_allows_dpc_and_sp_readback_while_strict_policy_and_writes_fail_closed() {
        let mut boot: Vec<u32> = Vec::new();
        let mut fail_fixups: Vec<usize> = Vec::new();
        let emit_bne_fail = |boot: &mut Vec<u32>, fixups: &mut Vec<usize>, rs: u32, rt: u32| {
            fixups.push(boot.len());
            boot.push(0x1400_0000 | (rs << 21) | (rt << 16)); // bne rs, rt, fail
            boot.push(0x0000_0000); // nop
        };
        // 1. Cold readback of DPC_START/END/CURRENT and SP_MEM_ADDR/SP_DRAM_ADDR == 0.
        boot.extend_from_slice(&[
            0x3c08_a410, // lui $t0, 0xa410
            0x8d09_0000, // lw  $t1, 0x00($t0) (DPC_START)
            0x8d0a_0004, // lw  $t2, 0x04($t0) (DPC_END)
            0x012a_4825, // or  $t1, $t1, $t2
            0x8d0a_0008, // lw  $t2, 0x08($t0) (DPC_CURRENT)
            0x012a_4825, // or  $t1, $t1, $t2
            0x3c0b_a404, // lui $t3, 0xa404
            0x8d6a_0000, // lw  $t2, 0x00($t3) (SP_MEM_ADDR)
            0x012a_4825, // or  $t1, $t1, $t2
            0x8d6a_0004, // lw  $t2, 0x04($t3) (SP_DRAM_ADDR)
            0x012a_4825, // or  $t1, $t1, $t2
        ]);
        emit_bne_fail(&mut boot, &mut fail_fixups, 9, 0); // $t1 != $zero

        // 2. Write routine to DMEM 0x100, latch SP DMA addresses, confirm readback
        //    is still 0 before DMA runs, then commit 16-byte DMEM -> RDRAM DMA.
        boot.extend_from_slice(&[
            0x3c0c_a400, // lui $t4, 0xa400
            0x3c09_2402, // lui $t1, 0x2402
            0x3529_0001, // ori $t1, $t1, 0x0001 (addiu $v0, $zero, 1)
            0xad89_0100, // sw  $t1, 0x100($t4)
            0x3c09_03e0, // lui $t1, 0x03e0
            0x3529_0008, // ori $t1, $t1, 0x0008 (jr $ra)
            0xad89_0104, // sw  $t1, 0x104($t4)
            0xad80_0108, // sw  $zero, 0x108($t4)
            0xad80_010c, // sw  $zero, 0x10c($t4)
            0x3409_0100, // ori $t1, $zero, 0x100
            0xad69_0000, // sw  $t1, 0($t3) (SP_MEM_ADDR latch)
            0x3c09_0020, // lui $t1, 0x0020
            0xad69_0004, // sw  $t1, 4($t3) (SP_DRAM_ADDR latch)
            0x8d69_0000, // lw  $t1, 0($t3) (readback still 0 pre-DMA)
            0x8d6a_0004, // lw  $t2, 4($t3) (readback still 0 pre-DMA)
            0x012a_4825, // or  $t1, $t1, $t2
        ]);
        emit_bne_fail(&mut boot, &mut fail_fixups, 9, 0);

        boot.extend_from_slice(&[
            0x3409_000f, // ori $t1, $zero, 0xf (16 bytes)
            0xad69_000c, // sw  $t1, 0xc($t3) (SP_WR_LEN)
            0x8d69_0000, // lw  $t1, 0($t3) (SP_MEM_ADDR == 0x110)
            0x340a_0110, // ori $t2, $zero, 0x110
        ]);
        emit_bne_fail(&mut boot, &mut fail_fixups, 9, 10);

        boot.extend_from_slice(&[
            0x8d69_0004, // lw  $t1, 4($t3) (SP_DRAM_ADDR == 0x0020_0010)
            0x3c0a_0020, // lui $t2, 0x0020
            0x354a_0010, // ori $t2, $t2, 0x0010
        ]);
        emit_bne_fail(&mut boot, &mut fail_fixups, 9, 10);

        // 3. Launch a modeled graphics task, read SP_MEM_ADDR/SP_DRAM_ADDR in a
        //    bank-independent telemetry sequence before the next CPU DMA, then commit
        //    a fresh CPU SP DMA to re-establish SP DMA readback, and read
        //    DPC_CURRENT/DPC_END in a bank-independent check (`DPC_CURRENT == DPC_END`).
        boot.extend_from_slice(&rsp_task_launch_prefix(1));
        boot.extend_from_slice(&[
            0x3c0b_a404, // lui $t3, 0xa404
            0x8d69_0000, // lw  $t1, 0($t3) (post-task SP_MEM_ADDR -> contrast fill)
            0x8d6a_0004, // lw  $t2, 4($t3) (post-task SP_DRAM_ADDR -> contrast fill)
            0x3c0d_8031, // lui $t5, 0x8031 (scratch telemetry slot, never executed)
            0xada9_0000, // sw  $t1, 0($t5)
            0xadaa_0004, // sw  $t2, 4($t5)
            0x3409_0200, // ori $t1, $zero, 0x200
            0xad69_0000, // sw  $t1, 0($t3) (SP_MEM_ADDR latch)
            0x3c09_0030, // lui $t1, 0x0030
            0xad69_0004, // sw  $t1, 4($t3) (SP_DRAM_ADDR latch)
            0x3409_0007, // ori $t1, $zero, 7 (8 bytes RDRAM -> DMEM)
            0xad69_0008, // sw  $t1, 8($t3) (SP_RD_LEN)
            0x8d69_0000, // lw  $t1, 0($t3) (SP_MEM_ADDR restored to 0x208)
            0x340a_0208, // ori $t2, $zero, 0x208
        ]);
        emit_bne_fail(&mut boot, &mut fail_fixups, 9, 10);

        boot.extend_from_slice(&[
            0x8d69_0004, // lw  $t1, 4($t3) (SP_DRAM_ADDR restored to 0x0030_0008)
            0x3c0a_0030, // lui $t2, 0x0030
            0x354a_0008, // ori $t2, $t2, 0x0008
        ]);
        emit_bne_fail(&mut boot, &mut fail_fixups, 9, 10);

        boot.extend_from_slice(&[
            0x3c08_a410, // lui $t0, 0xa410
            0x8d09_0004, // lw  $t1, 0x04($t0) (DPC_END -> fill)
            0x8d0a_0008, // lw  $t2, 0x08($t0) (DPC_CURRENT -> same fill)
        ]);
        emit_bne_fail(&mut boot, &mut fail_fixups, 9, 10);

        boot.extend_from_slice(&[
            0x3c08_8020, // lui $t0, 0x8020
            0x0100_0008, // jr  $t0
            0x0000_0000, // nop
        ]);
        let fail_idx = boot.len();
        boot.extend_from_slice(&[0x03e0_0008, 0x0000_0000]); // fail: jr $ra; nop
        for idx in fail_fixups {
            let delta = (fail_idx as i32 - (idx as i32 + 1)) as u16;
            boot[idx] |= u32::from(delta);
        }

        let rom = rom_with_boot_and_payload(&boot, &[]);
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::complete_modeled_tasks(4_096),
        )
        .expect("bank-independent post-task SP/DPC reads and post-DMA SP readback must succeed");
        assert_eq!(receipt.rsp_modeled_tasks, 1);
        assert_eq!(receipt.banks.len(), 1);
        assert_eq!(receipt.banks[0].bank, "boot_capture_80200000");

        // B1 negative control: a capture whose banks depend on post-task
        // SP_MEM_ADDR or SP_DRAM_ADDR readback before the next CPU SP DMA commits
        // (even after rewriting latches without starting a DMA) must be refused
        // by the contrast rerun.
        for (task_type, reg_off) in [(1u32, 0u16), (1u32, 4u16), (2u32, 0u16), (2u32, 4u16)] {
            let mut dep = rsp_task_launch_prefix(task_type);
            dep.extend_from_slice(&[
                0x3c0b_a404,                       // lui $t3, 0xa404
                0x3409_0100,                       // ori $t1, $zero, 0x100
                0xad69_0000,                       // sw  $t1, 0($t3) (latch only)
                0xad69_0004,                       // sw  $t1, 4($t3) (latch only)
                0x8d69_0000 | u32::from(reg_off),  // lw  $t1, reg_off($t3)
                0x1520_000c,                       // bne $t1, $zero, skip_dma
                0x0000_0000,                       // nop
                // PI DMA ROM 0x2000..0x200c -> PA 0x0020_0000, then enter it.
                0x3c08_a460, 0x3c09_0020, 0xad09_0000, 0x3c09_1000, 0x3529_2000, 0xad09_0004,
                0x2409_000b, 0xad09_000c, 0x3c08_8020, 0x0100_0008, 0x0000_0000,
                0x03e0_0008, // skip_dma: jr $ra
                0x0000_0000, // nop
            ]);
            let payload = [0x2402_0001, 0x03e0_0008, 0x0000_0000];
            let err = run_deterministic_boot_capture(
                &rom_with_boot_and_payload(&dep, &payload),
                BootCaptureConfigV1::complete_modeled_tasks(1_024),
            )
            .unwrap_err();
            assert!(
                matches!(err, BootCaptureError::ModeledSpReadbackDependentCapture { .. }),
                "SP-readback-dependent capture post-task (task={task_type}, off={reg_off}) must refuse, got {err:?}"
            );
        }

        // B2 negative control: a capture whose banks depend on post-graphics-task
        // DPC_START/END/CURRENT must be refused by the contrast rerun.
        for reg_off in [0x0000u16, 0x0004u16, 0x0008u16] {
            let mut dep = rsp_task_launch_prefix(1);
            dep.extend_from_slice(&[
                0x3c08_a410,                     // lui $t0, 0xa410
                0x8d09_0000 | u32::from(reg_off), // lw  $t1, reg_off($t0)
                0x1520_000c,                     // bne $t1, $zero, skip_dma (+12 -> jr $ra)
                0x0000_0000,                     // nop
                // PI DMA ROM 0x2000..0x200c -> PA 0x0020_0000, then enter it.
                0x3c08_a460, 0x3c09_0020, 0xad09_0000, 0x3c09_1000, 0x3529_2000, 0xad09_0004,
                0x2409_000b, 0xad09_000c, 0x3c08_8020, 0x0100_0008, 0x0000_0000,
                0x03e0_0008, // skip_dma: jr $ra
                0x0000_0000, // nop
            ]);
            let payload = [0x2402_0001, 0x03e0_0008, 0x0000_0000];
            let err = run_deterministic_boot_capture(
                &rom_with_boot_and_payload(&dep, &payload),
                BootCaptureConfigV1::complete_modeled_tasks(1_024),
            )
            .unwrap_err();
            assert!(
                matches!(err, BootCaptureError::ModeledDpcDependentCapture { .. }),
                "DPC-dependent capture after graphics task (off={reg_off:#x}) must refuse, got {err:?}"
            );
        }

        // Audio-only modeled tasks do not touch DPC, so branching on DPC_CURRENT == 0
        // after M_AUDTASK remains hardware-established and admits cleanly.
        let mut aud = rsp_task_launch_prefix(2);
        aud.extend_from_slice(&[
            0x3c08_a410, // lui $t0, 0xa410
            0x8d09_0008, // lw  $t1, 0x08($t0) (DPC_CURRENT == 0)
            0x1520_000c, // bne $t1, $zero, skip_dma
            0x0000_0000, // nop
            0x3c08_a460, 0x3c09_0020, 0xad09_0000, 0x3c09_1000, 0x3529_2000, 0xad09_0004,
            0x2409_000b, 0xad09_000c, 0x3c08_8020, 0x0100_0008, 0x0000_0000,
            0x03e0_0008, 0x0000_0000,
        ]);
        let aud_receipt = run_deterministic_boot_capture(
            &rom_with_boot_and_payload(&aud, &[0x2402_0001, 0x03e0_0008, 0x0000_0000]),
            BootCaptureConfigV1::complete_modeled_tasks(1_024),
        )
        .expect("DPC_CURRENT remains reset 0 after audio-only modeled task");
        assert_eq!(aud_receipt.rsp_modeled_tasks, 1);
        assert_eq!(aud_receipt.banks.len(), 1);

        // Negative controls under StopAtFirstLaunch: reading DPC_START/END/CURRENT
        // and SP_MEM_ADDR/SP_DRAM_ADDR still faults loudly.
        for (hi, lo) in [
            (0xa410u16, 0x0000u16), // DPC_START
            (0xa410u16, 0x0004u16), // DPC_END
            (0xa410u16, 0x0008u16), // DPC_CURRENT
            (0xa404u16, 0x0000u16), // SP_MEM_ADDR
            (0xa404u16, 0x0004u16), // SP_DRAM_ADDR
        ] {
            let probe = [
                0x3c08_0000 | u32::from(hi), // lui $t0, hi
                0x8d09_0000 | u32::from(lo), // lw  $t1, lo($t0)
                0x03e0_0008,                 // jr  $ra
                0x0000_0000,                 // nop
            ];
            let err = run_deterministic_boot_capture(
                &rom_with_boot_and_payload(&probe, &[]),
                BootCaptureConfigV1::stop_at_first_launch(128),
            )
            .unwrap_err();
            assert!(
                matches!(err, BootCaptureError::ExecutionFault { .. }),
                "StopAtFirstLaunch read of {hi:#x}:{lo:#x} must fault loudly, got {err:?}"
            );
        }

        // Negative controls under CompleteModeledTasks: SP_RD_LEN/SP_WR_LEN reads
        // and DPC_START/END/CURRENT writes still fail closed.
        for (hi, lo, is_write) in [
            (0xa404u16, 0x0008u16, false), // SP_RD_LEN read
            (0xa404u16, 0x000cu16, false), // SP_WR_LEN read
            (0xa410u16, 0x0000u16, true),  // DPC_START write
            (0xa410u16, 0x0004u16, true),  // DPC_END write
            (0xa410u16, 0x0008u16, true),  // DPC_CURRENT write
        ] {
            let op = if is_write { 0xad00_0000 } else { 0x8d09_0000 };
            let probe = [
                0x3c08_0000 | u32::from(hi), // lui $t0, hi
                op | u32::from(lo),          // sw/lw
                0x03e0_0008,                 // jr  $ra
                0x0000_0000,                 // nop
            ];
            let err = run_deterministic_boot_capture(
                &rom_with_boot_and_payload(&probe, &[]),
                BootCaptureConfigV1::complete_modeled_tasks(128),
            )
            .unwrap_err();
            assert!(
                matches!(err, BootCaptureError::ExecutionFault { .. }),
                "CompleteModeledTasks {} of {hi:#x}:{lo:#x} must fault loudly, got {err:?}",
                if is_write { "write" } else { "read" }
            );
        }
    }

    #[test]
    fn w4_contrast_trims_fill_dependent_bss_tail_and_preserves_rederivation() {
        // Case 1: Post-task SP_DRAM_ADDR + DPC_CURRENT written into a `.bss`
        // telemetry tail inside the same contiguous guest-written span as code.
        // Code lives at [0x8020_0000, 0x8020_0010), immutable padding at
        // [0x8020_0010, 0x8020_0040), and fill-dependent `.bss` telemetry at
        // [0x8020_0040, 0x8020_0050) (DPC_CURRENT at +0x40, SP_DRAM_ADDR at
        // +0x44, SP_MEM_ADDR at +0x48, trailing zero at +0x4c).
        let mut boot = rsp_task_launch_prefix(1);
        boot.extend_from_slice(&[
            // PI DMA 0x50 bytes from ROM 0x2000 -> PA 0x0020_0000 (contiguous span).
            0x3c08_a460, // lui   $t0, 0xa460
            0x3c09_0020, // lui   $t1, 0x0020
            0xad09_0000, // sw    $t1, 0($t0) (PI_DRAM_ADDR)
            0x3c09_1000, // lui   $t1, 0x1000
            0x3529_2000, // ori   $t1, $t1, 0x2000
            0xad09_0004, // sw    $t1, 4($t0) (PI_CART_ADDR)
            0x2409_004f, // addiu $t1, $zero, 0x4f (80 bytes)
            0xad09_000c, // sw    $t1, 12($t0) (PI_WR_LEN)
            // Store post-task DPC_CURRENT, SP_DRAM_ADDR, SP_MEM_ADDR into `.bss` tail.
            0x3c0a_8020, // lui   $t2, 0x8020
            0x3c0b_a410, // lui   $t3, 0xa410
            0x8d6c_0008, // lw    $t4, 8($t3) (DPC_CURRENT)
            0xad4c_0040, // sw    $t4, 0x40($t2)
            0x3c0b_a404, // lui   $t3, 0xa404
            0x8d6c_0004, // lw    $t4, 4($t3) (SP_DRAM_ADDR)
            0xad4c_0044, // sw    $t4, 0x44($t2)
            0x8d6c_0000, // lw    $t4, 0($t3) (SP_MEM_ADDR)
            0xad4c_0048, // sw    $t4, 0x48($t2)
            // Enter code at 0x8020_0000.
            0x0140_0008, // jr    $t2
            0x0000_0000, // nop
        ]);
        let mut payload = vec![0u32; 20]; // 80 bytes
        payload[0] = 0x2402_0007; // addiu $v0, $zero, 7
        payload[1] = 0x03e0_0008; // jr    $ra
        payload[2] = 0x0000_0000; // nop
        let rom = rom_with_boot_and_payload(&boot, &payload);

        let config = BootCaptureConfigV1::complete_modeled_tasks(4_096);
        let receipt = run_deterministic_boot_capture(&rom, config)
            .expect("fill-dependent .bss tail must trim cleanly and pass contrast");
        assert_eq!(receipt.rsp_modeled_tasks, 1);
        assert_eq!(receipt.banks.len(), 1);
        let bank = &receipt.banks[0];
        assert_eq!(bank.bank, "boot_capture_80200000");
        assert_eq!(bank.va_start, 0x8020_0000);
        assert_eq!(
            bank.va_end, 0x8020_0040,
            "fill-dependent .bss words [0x8020_0040..0x8020_0050) must be trimmed"
        );
        assert_eq!(bank.bytes.len(), 0x40);
        verify_live_rdram_against_boot_capture_bank(bank, &bank.bytes)
            .expect("trimmed bank SHA-256 must verify against immutable bytes");

        // Admission and cold uncached re-derivation must match trimmed bytes exactly,
        // and requesting bytes reaching into the trimmed `.bss` tail must fail closed.
        let mut facts = FactDb::new();
        seed_synthetic_boot_bank_facts(&mut facts);
        admit_boot_capture_receipt(&rom, &mut facts, &receipt)
            .expect("trimmed receipt must admit cleanly into FactDb");
        let rederived = rederive_boot_capture_physical_span_v1(
            &rom,
            config,
            bank.physical_start,
            bank.va_end - bank.va_start,
            bank.generation,
        )
        .expect("cold uncached re-derivation of trimmed span must succeed");
        assert_eq!(rederived, bank.bytes);
        assert!(
            matches!(
                rederive_boot_capture_physical_span_v1(&rom, config, 0x0020_0000, 0x50, 0),
                Err(BootCaptureError::RederivationFailed { .. })
            ),
            "re-derivation must refuse spans extending into trimmed fill-dependent .bss"
        );

        // Case 2: PI Domain 2 SRAM save word copied into a `.bss` tail inside the
        // captured span must also trim cleanly and pass save contrast.
        let save_boot = [
            0x3c08_a460, // lui   $t0, 0xa460
            0x3c09_0020, // lui   $t1, 0x0020
            0xad09_0000, // sw    $t1, 0($t0)
            0x3c09_1000, // lui   $t1, 0x1000
            0x3529_2000, // ori   $t1, $t1, 0x2000
            0xad09_0004, // sw    $t1, 4($t0)
            0x2409_004f, // addiu $t1, $zero, 0x4f (80 bytes)
            0xad09_000c, // sw    $t1, 12($t0)
            0x3c0b_a800, // lui   $t3, 0xa800 (PI Dom2 SRAM)
            0x8d6c_0000, // lw    $t4, 0($t3) (erased 0xff.. vs contrast 0x5a..)
            0x3c0a_8020, // lui   $t2, 0x8020
            0xad4c_0040, // sw    $t4, 0x40($t2) (save buffer in .bss tail)
            0x0140_0008, // jr    $t2
            0x0000_0000, // nop
        ];
        let save_rom = rom_with_boot_and_payload(&save_boot, &payload);
        let save_receipt = run_deterministic_boot_capture(
            &save_rom,
            BootCaptureConfigV1::stop_at_first_launch(4_096),
        )
        .expect("SRAM save word in non-code .bss tail must trim cleanly");
        assert_eq!(save_receipt.banks.len(), 1);
        assert_eq!(save_receipt.banks[0].va_start, 0x8020_0000);
        assert_eq!(save_receipt.banks[0].va_end, 0x8020_0040);
    }

    #[test]
    fn w4_contrast_refuses_fill_dependent_code_word_and_jump_table_word() {
        // Case A: Executed instruction word depends on post-task SP_DRAM_ADDR.
        let mut exec_code_boot = rsp_task_launch_prefix(1);
        exec_code_boot.extend_from_slice(&[
            0x3c08_a404, // lui   $t0, 0xa404
            0x8d09_0004, // lw    $t1, 4($t0) (SP_DRAM_ADDR)
            0x3129_00ff, // andi  $t1, $t1, 0x00ff
            0x3c0a_2402, // lui   $t2, 0x2402 (addiu $v0, $zero, imm)
            0x0149_5025, // or    $t2, $t2, $t1 (instruction word depends on fill!)
            0x3c0b_8020, // lui   $t3, 0x8020
            0xad6a_0000, // sw    $t2, 0($t3)
            0x3c0c_03e0, // lui   $t4, 0x03e0
            0x358c_0008, // ori   $t4, $t4, 0x0008 (jr $ra)
            0xad6c_0004, // sw    $t4, 4($t3)
            0xad60_0008, // sw    $zero, 8($t3)
            0x0160_0008, // jr    $t3
            0x0000_0000, // nop
        ]);
        let err_exec = run_deterministic_boot_capture(
            &rom_with_boot_and_payload(&exec_code_boot, &[]),
            BootCaptureConfigV1::complete_modeled_tasks(4_096),
        )
        .unwrap_err();
        assert!(
            matches!(err_exec, BootCaptureError::ModeledSpReadbackDependentCapture { .. }),
            "fill-dependent executed instruction must fail closed, got {err_exec:?}"
        );

        // Case B: Untaken CFG-reachable branch arm instruction depends on post-task SP_DRAM_ADDR.
        // Code at 0x8020_0000 executes `bne $a0, $zero, 0x8020_0010; nop; jr $ra; nop;` with
        // $a0 == 0 so 0x8020_0010 is NOT executed, but IS CFG-reachable ProvenCode.
        let mut untaken_boot = rsp_task_launch_prefix(1);
        untaken_boot.extend_from_slice(&[
            0x3c08_a460, 0x3c09_0020, 0xad09_0000, 0x3c09_1000, 0x3529_2000, 0xad09_0004,
            0x2409_001f, 0xad09_000c, // PI DMA 32 bytes ROM 0x2000 -> PA 0x0020_0000
            0x3c08_a404,              // lui   $t0, 0xa404
            0x8d09_0004,              // lw    $t1, 4($t0) (SP_DRAM_ADDR)
            0x3129_00ff,              // andi  $t1, $t1, 0x00ff
            0x3c0a_2402,              // lui   $t2, 0x2402
            0x0149_5025,              // or    $t2, $t2, $t1
            0x3c0b_8020,              // lui   $t3, 0x8020
            0xad6a_0010,              // sw    $t2, 0x10($t3) (untaken arm instruction!)
            0x0000_2025,              // move  $a0, $zero
            0x0160_0008,              // jr    $t3
            0x0000_0000,              // nop
        ]);
        let untaken_payload = [
            0x1480_0003, // 0x00: bne   $a0, $zero, +3 (0x10)
            0x0000_0000, // 0x04: nop
            0x03e0_0008, // 0x08: jr    $ra
            0x0000_0000, // 0x0c: nop
            0x2402_0000, // 0x10: addiu $v0, $zero, <overwritten>
            0x03e0_0008, // 0x14: jr    $ra
            0x0000_0000, // 0x18: nop
            0x0000_0000, // 0x1c: nop
        ];
        let err_untaken = run_deterministic_boot_capture(
            &rom_with_boot_and_payload(&untaken_boot, &untaken_payload),
            BootCaptureConfigV1::complete_modeled_tasks(4_096),
        )
        .unwrap_err();
        assert!(
            matches!(
                err_untaken,
                BootCaptureError::ModeledSpReadbackDependentCapture { .. }
            ),
            "fill-dependent untaken CFG code word must fail closed, got {err_untaken:?}"
        );

        // Case C: Jump-table slot (even for an UNTAKEN switch case!) depends on post-task
        // SP_DRAM_ADDR. Runtime enters with $a0 = 0 (executes jtbl[0] -> case0), while
        // jtbl[1] at 0x8020_0044 holds 0x8020_0034 when SP_DRAM_ADDR == 0 and 0x8020_0028
        // when SP_DRAM_ADDR != 0. Must fail closed rather than trimming the jump table.
        let mut jtbl_boot = rsp_task_launch_prefix(1);
        jtbl_boot.extend_from_slice(&[
            0x3c08_a460, 0x3c09_0020, 0xad09_0000, 0x3c09_1000, 0x3529_2000, 0xad09_0004,
            0x2409_0047, 0xad09_000c, // PI DMA 72 bytes ROM 0x2000 -> PA 0x0020_0000
            0x3c08_a404,              // lui   $t0, 0xa404
            0x8d09_0004,              // lw    $t1, 4($t0) (SP_DRAM_ADDR)
            0x3c0b_8020,              // lui   $t3, 0x8020
            0x1120_0003,              // beq   $t1, $zero, keep_case0 (+3)
            0x0000_0000,              // nop
            0x256a_0028,              // addiu $t2, $t3, 0x28 (default target)
            0xad6a_0044,              // sw    $t2, 0x44($t3) (overwrite jtbl[1]!)
            // keep_case0:
            0x0000_2025,              // move  $a0, $zero (always executes case 0)
            0x0160_0008,              // jr    $t3
            0x0000_0000,              // nop
        ]);
        let jtbl_payload = [
            0x2c88_0002, // 0x00: sltiu $t0, $a0, 2
            0x1100_0008, // 0x04: beq   $t0, $zero, +8 (0x28)
            0x0000_0000, // 0x08: nop
            0x0004_4880, // 0x0c: sll   $t1, $a0, 2
            0x3c0a_8020, // 0x10: lui   $t2, 0x8020
            0x254a_0040, // 0x14: addiu $t2, $t2, 0x40
            0x0149_5021, // 0x18: addu  $t2, $t2, $t1
            0x8d4a_0000, // 0x1c: lw    $t2, 0($t2)
            0x0140_0008, // 0x20: jr    $t2
            0x0000_0000, // 0x24: nop
            0x2402_0000, // 0x28: addiu $v0, $zero, 0 (default)
            0x03e0_0008, // 0x2c: jr    $ra
            0x0000_0000, // 0x30: nop
            0x2402_0001, // 0x34: addiu $v0, $zero, 1 (case 0)
            0x03e0_0008, // 0x38: jr    $ra
            0x0000_0000, // 0x3c: nop
            0x8020_0034, // 0x40: jtbl[0] -> case 0
            0x8020_0034, // 0x44: jtbl[1] -> case 0 (or 0x8020_0028 in contrast!)
        ];
        let err_jtbl = run_deterministic_boot_capture(
            &rom_with_boot_and_payload(&jtbl_boot, &jtbl_payload),
            BootCaptureConfigV1::complete_modeled_tasks(4_096),
        )
        .unwrap_err();
        assert!(
            matches!(err_jtbl, BootCaptureError::ModeledSpReadbackDependentCapture { .. }),
            "fill-dependent jump-table word must fail closed, got {err_jtbl:?}"
        );
    }

    #[test]
    fn w4_contrast_splits_interior_fill_dependent_bss_between_two_code_segments() {
        // Code A at [0x8020_0000, 0x8020_0024) calls executed Code B at 0x8020_0028
        // and has an untaken branch tail-jumping to Code C at 0x8020_0034. A
        // fill-dependent SP_DRAM_ADDR word sits in the middle at 0x8020_0024.
        // Contrast trimming must split into two banks (`boot_capture_80200000`
        // and `boot_capture_80200028`) excluding 0x8020_0024, preserve Code C's
        // incoming root, admit cleanly, and re-derive both spans cold.
        let mut boot = rsp_task_launch_prefix(1);
        boot.extend_from_slice(&[
            0x3c08_a460, 0x3c09_0020, 0xad09_0000, 0x3c09_1000, 0x3529_2000, 0xad09_0004,
            0x2409_003f, 0xad09_000c, // PI DMA 64 bytes ROM 0x2000 -> PA 0x0020_0000
            0x3c08_a404,              // lui   $t0, 0xa404
            0x8d09_0004,              // lw    $t1, 4($t0) (SP_DRAM_ADDR)
            0x3c0a_8020,              // lui   $t2, 0x8020
            0xad49_0024,              // sw    $t1, 0x24($t2) (interior .bss word)
            0x0000_2025,              // move  $a0, $zero
            0x0140_0008,              // jr    $t2
            0x0000_0000,              // nop
        ]);
        let payload = [
            // Code A [0x8020_0000..0x8020_0024):
            0x1480_0005, // 0x00: bne   $a0, $zero, +5 (lands at 0x18)
            0x03e0_8025, // 0x04: move  $s0, $ra
            0x0c08_000a, // 0x08: jal   0x8020_0028 (Code B)
            0x0000_0000, // 0x0c: nop
            0x0200_0008, // 0x10: jr    $s0
            0x0000_0000, // 0x14: nop
            0x0808_000d, // 0x18: j     0x8020_0034 (untaken tail to Code C)
            0x0000_0000, // 0x1c: nop
            0x0000_0000, // 0x20: padding
            // Interior fill-dependent `.bss` word at 0x8020_0024:
            0x0000_0000, // 0x24: overwritten with SP_DRAM_ADDR
            // Code B [0x8020_0028..0x8020_0034):
            0x2402_0001, // 0x28: addiu $v0, $zero, 1
            0x03e0_0008, // 0x2c: jr    $ra
            0x0000_0000, // 0x30: nop
            // Code C [0x8020_0034..0x8020_0040):
            0x2402_0002, // 0x34: addiu $v0, $zero, 2
            0x03e0_0008, // 0x38: jr    $ra
            0x0000_0000, // 0x3c: nop
        ];
        let rom = rom_with_boot_and_payload(&boot, &payload);
        let config = BootCaptureConfigV1::complete_modeled_tasks(4_096);
        let receipt = run_deterministic_boot_capture(&rom, config)
            .expect("interior fill-dependent .bss word must split into two clean code banks");
        assert_eq!(receipt.banks.len(), 2);
        assert_eq!(receipt.banks[0].bank, "boot_capture_80200000");
        assert_eq!(receipt.banks[0].va_start, 0x8020_0000);
        assert_eq!(receipt.banks[0].va_end, 0x8020_0024);
        assert_eq!(receipt.banks[1].bank, "boot_capture_80200028");
        assert_eq!(receipt.banks[1].va_start, 0x8020_0028);
        assert_eq!(receipt.banks[1].va_end, 0x8020_0040);
        assert!(
            receipt.banks[1].seed_roots.contains(&0x8020_0028)
                && receipt.banks[1].seed_roots.contains(&0x8020_0034),
            "second split bank must retain both executed Code B and incoming-CFG Code C roots: {:?}",
            receipt.banks[1].seed_roots
        );

        let mut facts = FactDb::new();
        seed_synthetic_boot_bank_facts(&mut facts);
        admit_boot_capture_receipt(&rom, &mut facts, &receipt)
            .expect("split receipt must admit cleanly into FactDb");
        for bank in &receipt.banks {
            let rederived = rederive_boot_capture_physical_span_v1(
                &rom,
                config,
                bank.physical_start,
                bank.va_end - bank.va_start,
                bank.generation,
            )
            .expect("cold re-derivation of split bank must succeed");
            assert_eq!(rederived, bank.bytes);
        }
        assert!(
            matches!(
                rederive_boot_capture_physical_span_v1(&rom, config, 0x0020_0024, 4, 0),
                Err(BootCaptureError::RederivationFailed { .. })
            ),
            "excluded interior .bss word must not be re-derivable"
        );
    }

    #[test]
    fn trim_trailing_zero_bss_tail_trims_large_zero_run_and_preserves_small_padding() {
        // Synthetic boot writes 12 bytes of code at 0x8020_0000 (`addiu; jr $ra; nop`),
        // immediately followed by a contiguous zero-clear loop over [0x8020_000c, 0x8022_0000)
        // (128 KiB - 12 bytes >= 64 KiB), then jumps to 0x8020_0000.
        let make_bzero_rom = |clear_end_hi: u16| {
            let mut raw = vec![0u8; 0x2000];
            put_u32(&mut raw, 0x00, 0x8037_1240);
            put_u32(&mut raw, 0x08, 0x8000_0400);
            let boot_words: &[u32] = &[
                0x3c08_8020,                         // lui   $t0, 0x8020
                0x3c09_2402,                         // lui   $t1, 0x2402
                0x3529_0011,                         // ori   $t1, $t1, 0x0011 (addiu $v0,$zero,0x11)
                0xad09_0000,                         // sw    $t1, 0($t0)
                0x3c09_03e0,                         // lui   $t1, 0x03e0
                0x3529_0008,                         // ori   $t1, $t1, 0x0008 (jr $ra)
                0xad09_0004,                         // sw    $t1, 4($t0)
                0xad00_0008,                         // sw    $zero, 8($t0) (nop delay slot)
                // Zero-clear loop from 0x8020_000c to `clear_end_hi << 16`:
                0x2508_000c,                         // addiu $t0, $t0, 12
                0x3c0a_0000 | u32::from(clear_end_hi), // lui   $t2, clear_end_hi
                // loop (index 10):
                0xad00_0000,                         // sw    $zero, 0($t0)
                0x2508_0004,                         // addiu $t0, $t0, 4
                0x150a_fffd,                         // bne   $t0, $t2, loop (12 -> 10: -3)
                0x0000_0000,                         // nop
                0x0808_0000,                         // j     0x8020_0000
                0x0000_0000,                         // nop
            ];
            for (i, &w) in boot_words.iter().enumerate() {
                put_u32(&mut raw, 0x1000 + i * 4, w);
            }
            normalize(&raw).unwrap()
        };

        // Case 1: 128 KiB trailing zero BSS (`0x8020_0000..0x8022_0000`) is trimmed to
        // `last_nonzero_end (0x08) + 8 = 0x10`, keeping `jr $ra` + `nop` delay slot intact.
        let large_rom = make_bzero_rom(0x8022);
        let large_receipt = run_deterministic_boot_capture(
            &large_rom,
            BootCaptureConfigV1::stop_at_first_launch(200_000),
        )
        .expect("large zero-BSS tail capture must succeed");
        assert_eq!(large_receipt.banks.len(), 1);
        assert_eq!(large_receipt.banks[0].va_start, 0x8020_0000);
        assert_eq!(
            large_receipt.banks[0].va_end, 0x8020_0010,
            "128 KiB trailing zero BSS must be trimmed while preserving delay-slot nop"
        );
        let mut facts = FactDb::new();
        seed_synthetic_boot_bank_facts(&mut facts);
        admit_boot_capture_receipt(&large_rom, &mut facts, &large_receipt)
            .expect("trimmed receipt must admit and re-derive deterministically");

        // Case 2 (negative control): sub-64 KiB padding (`0x8020_0000..0x8020_8000`, 32 KiB)
        // must remain completely untouched.
        let mut small_raw = vec![0u8; 0x2000];
        put_u32(&mut small_raw, 0x00, 0x8037_1240);
        put_u32(&mut small_raw, 0x08, 0x8000_0400);
        let small_boot: &[u32] = &[
            0x3c08_8020, // lui   $t0, 0x8020
            0x3c09_2402, // lui   $t1, 0x2402
            0x3529_0011, // ori   $t1, $t1, 0x0011
            0xad09_0000, // sw    $t1, 0($t0)
            0x3c09_03e0, // lui   $t1, 0x03e0
            0x3529_0008, // ori   $t1, $t1, 0x0008
            0xad09_0004, // sw    $t1, 4($t0)
            0xad00_0008, // sw    $zero, 8($t0)
            0x2508_000c, // addiu $t0, $t0, 12
            0x3c0a_8020, // lui   $t2, 0x8020
            0x354a_8000, // ori   $t2, $t2, 0x8000 (32 KiB < 64 KiB threshold)
            0xad00_0000, // sw    $zero, 0($t0)
            0x2508_0004, // addiu $t0, $t0, 4
            0x150a_fffd, // bne   $t0, $t2, -3
            0x0000_0000, // nop
            0x0808_0000, // j     0x8020_0000
            0x0000_0000, // nop
        ];
        for (i, &w) in small_boot.iter().enumerate() {
            put_u32(&mut small_raw, 0x1000 + i * 4, w);
        }
        let small_rom = normalize(&small_raw).unwrap();
        let small_receipt = run_deterministic_boot_capture(
            &small_rom,
            BootCaptureConfigV1::stop_at_first_launch(100_000),
        )
        .expect("sub-64 KiB padding capture must succeed");
        assert_eq!(small_receipt.banks.len(), 1);
        assert_eq!(
            small_receipt.banks[0].va_end, 0x8020_8000,
            "sub-64 KiB trailing zero padding must not be trimmed"
        );
    }

    #[test]
    fn trim_trailing_zero_bss_tail_edge_cases() {
        let mk_geom = |va_start: u32, len: u32| CapturedSpanGeometry {
            physical: PhysicalSpan::try_new(0x0020_0000, 0x0020_0000 + len).unwrap(),
            virtual_span: VirtualSpan::try_new(va_start, va_start + len).unwrap(),
        };

        // 1. Exact threshold: keep_end = 0x10 (code 8B + 8B guard);
        //    0x1000c bytes total -> 0x0fffc (< 64 KiB) trailing zeros: untouched.
        let mut geom_under = mk_geom(0x8020_0000, 0x0001_000c);
        let mut bytes_under = vec![0u8; 0x0001_000c];
        put_u32(&mut bytes_under, 0x04, 0x03e0_0008);
        trim_trailing_zero_bss_tail(&mut geom_under, &mut bytes_under, 0x8020_0008);
        assert_eq!(bytes_under.len(), 0x0001_000c);
        assert_eq!(geom_under.virtual_span.end, 0x8021_000c);

        // 2. Exact threshold: 0x10010 bytes total -> 0x10000 (== 64 KiB) trailing zeros: trimmed.
        let mut geom_exact = mk_geom(0x8020_0000, 0x0001_0010);
        let mut bytes_exact = vec![0u8; 0x0001_0010];
        put_u32(&mut bytes_exact, 0x04, 0x03e0_0008);
        trim_trailing_zero_bss_tail(&mut geom_exact, &mut bytes_exact, 0x8020_0008);
        assert_eq!(bytes_exact.len(), 0x10);
        assert_eq!(geom_exact.virtual_span.end, 0x8020_0010);
        assert_eq!(geom_exact.physical.end, 0x0020_0010);

        // 3. Step-2 `min_required_va_end` beyond `last_nonzero_end` preserves the required root.
        let mut geom_root = mk_geom(0x8020_0000, 0x0002_0000);
        let mut bytes_root = vec![0u8; 0x0002_0000];
        put_u32(&mut bytes_root, 0x00, 0x03e0_0008);
        trim_trailing_zero_bss_tail(&mut geom_root, &mut bytes_root, 0x8020_1008);
        assert_eq!(bytes_root.len(), 0x1008);
        assert_eq!(geom_root.virtual_span.end, 0x8020_1008);

        // 4. All-zero buffer shrinks to 8 bytes (subsequently rejected by Step-2 non-zero gate).
        let mut geom_zero = mk_geom(0x8020_0000, 0x0002_0000);
        let mut bytes_zero = vec![0u8; 0x0002_0000];
        trim_trailing_zero_bss_tail(&mut geom_zero, &mut bytes_zero, 0x8020_0008);
        assert_eq!(bytes_zero.len(), 8);
        assert_eq!(geom_zero.virtual_span.end, 0x8020_0008);

        // 5. High VA near `u32::MAX` (`0xfffe_0000..0xffff_fffc`) saturates safely without wrap.
        let mut geom_hi = mk_geom(0xfffe_0000, 0x0001_fffc);
        let mut bytes_hi = vec![0u8; 0x0001_fffc];
        put_u32(&mut bytes_hi, 0x04, 0x03e0_0008);
        trim_trailing_zero_bss_tail(&mut geom_hi, &mut bytes_hi, 0xfffe_0008);
        assert_eq!(bytes_hi.len(), 0x10);
        assert_eq!(geom_hi.virtual_span.end, 0xfffe_0010);
    }

    #[test]
    fn w1_same_unit_cpu_self_rewrite_allows_identical_word_and_refuses_mutation() {
        // Case A: guest-written routine at 0x8020_0000 rewrites its own `sw`
        // instruction word with the exact existing word -> succeeds with gen 0.
        let make_boot = || {
            let mut boot = vec![0x03e0_8025]; // or $s0, $ra, $zero
            boot.extend(pi_transfer(0x0020_0000, 0x1000_2000, 24, PI_WR_LEN));
            boot.extend_from_slice(&[
                0x3c08_8020, // lui $t0, 0x8020
                0x0c08_0000, // jal 0x8020_0000
                0x0000_0000, // nop
                0x0200_f825, // or $ra, $s0, $zero
                0x03e0_0008, // jr $ra
                0x0000_0000, // nop
            ]);
            boot
        };
        let identical_payload = [
            0x8d09_0008u32, // lw   $t1, 8($t0)   (loads `sw $t1, 8($t0)`)
            0x0000_0000,    // nop
            0xad09_0008,    // sw   $t1, 8($t0)   (identical self-rewrite!)
            0x03e0_0008,    // jr   $ra
            0x0000_0000,    // nop
            0x0000_0000,
        ];
        let ok_receipt = run_deterministic_boot_capture(
            &rom_with_boot_and_payload(&make_boot(), &identical_payload),
            BootCaptureConfigV1::stop_at_first_launch(4_096),
        )
        .expect("identical CPU self-rewrite must succeed");
        assert_eq!(ok_receipt.banks.len(), 1);
        assert_eq!(ok_receipt.banks[0].generation, 0);
        assert_eq!(ok_receipt.banks[0].va_start, 0x8020_0000);

        // Case B: flipping a single bit of the instruction word before storing
        // it back onto itself MUST still fail closed with CapturedCodeOverwrittenDuringBoot.
        let mutated_payload = [
            0x8d09_0008u32, // lw   $t1, 8($t0)
            0x3929_0001,    // xori $t1, $t1, 1   (1-bit mutation!)
            0xad09_0008,    // sw   $t1, 8($t0)
            0x03e0_0008,    // jr   $ra
            0x0000_0000,    // nop
            0x0000_0000,
        ];
        let err = run_deterministic_boot_capture(
            &rom_with_boot_and_payload(&make_boot(), &mutated_payload),
            BootCaptureConfigV1::stop_at_first_launch(4_096),
        )
        .unwrap_err();
        assert_eq!(
            err,
            BootCaptureError::CapturedCodeOverwrittenDuringBoot {
                physical_address: 0x0020_0008,
            }
        );

        // Case C: KUSEG TLB alias executing IPL3 boot physical words copies its
        // own `sw` word back from Cart ROM onto KSEG0 (`PA 0x0000_0808`).
        let mut raw = vec![0u8; 0x3000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, 0x8000_0400);
        let kuseg_boot = [
            0x4080_2800u32, // mtc0  $zero, PageMask (4 KiB)
            0x3c08_0020,    // lui   $t0, 0x0020     (EntryHi VPN2 = 0x0020_0000)
            0x4088_5000,    // mtc0  $t0, EntryHi
            0x2408_001b,    // addiu $t0, $zero, 0x1b (even PFN=0 -> PA 0x0000_0000, D|V|G)
            0x4088_1000,    // mtc0  $t0, EntryLo0
            0x2408_0001,    // addiu $t0, $zero, 1    (odd invalid)
            0x4088_1800,    // mtc0  $t0, EntryLo1
            0x4080_0000,    // mtc0  $zero, Index
            0x4200_0002,    // tlbwi
            0x03e0_8025,    // or    $s0, $ra, $zero
            0x3c08_0020,    // lui   $t0, 0x0020
            0x3508_0800,    // ori   $t0, $t0, 0x0800
            0x0100_f809,    // jalr  $t0
            0x0000_0000,    // nop
            0x0200_f825,    // or    $ra, $s0, $zero
            0x03e0_0008,    // jr    $ra
            0x0000_0000,    // nop
        ];
        for (i, &w) in kuseg_boot.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + i * 4, w);
        }
        // Routine at PA 0x0000_0800 (ROM offset 0x1400, KUSEG VA 0x0020_0800):
        let alias_routine = [
            0x3c0a_b000u32, // lui $t2, 0xb000
            0x8d4b_140c,    // lw  $t3, 0x140c($t2)  (reads ROM word for `sw` at PA 0x080c)
            0x3c0c_8000,    // lui $t4, 0x8000
            0xad8b_080c,    // sw  $t3, 0x080c($t4)  (identical self-rewrite at PA 0x080c!)
            0x03e0_0008,    // jr  $ra
            0x0000_0000,    // nop
        ];
        for (i, &w) in alias_routine.iter().enumerate() {
            put_u32(&mut raw, 0x1400 + i * 4, w);
        }
        let kuseg_rom = normalize(&raw).unwrap();
        let kuseg_receipt = run_deterministic_boot_capture(
            &kuseg_rom,
            BootCaptureConfigV1::stop_at_first_launch(4_096),
        )
        .expect("identical KUSEG alias self-copy must succeed");
        assert_eq!(kuseg_receipt.banks.len(), 1);
        assert_eq!(kuseg_receipt.banks[0].generation, 0);
        assert_eq!(kuseg_receipt.banks[0].va_start, 0x0020_0400);
    }

    #[test]
    fn w2_pi_cartridge_write_latch_parity() {
        // Encode a synthetic boot program that exercises every PI cart write-latch
        // invariant and traps on any mismatch (jumping to unwritten 0x8030_0000):
        //   1. Direct `sw` to Cart ROM sets PI_STATUS_IO_BUSY (0x02) and latches word.
        //   2. A second `sw` while latched is ignored (first write wins).
        //   3. An immediate `lw` at a different Cart ROM offset returns the latched word
        //      once and clears PI_STATUS_IO_BUSY; the next `lw` reads ROM bytes.
        //   4. `PI_STATUS_RESET` (0x01) clears a pending latch immediately.
        //   5. Waiting > `RcpPiTiming::direct_word_read_cycles` (194) instructions expires
        //      the latch and clears PI_STATUS_IO_BUSY without a read.
        let fail_jump = 0x080c_0000u32; // j 0x8030_0000 (unwritten -> loud trap)
        let mut boot: Vec<u32> = Vec::new();
        let emit_assert_eq_reg = |out: &mut Vec<u32>, reg_a: u32, reg_b: u32| {
            // beq reg_a, reg_b, +3; nop; j 0x8030_0000; nop
            out.push(0x1000_0003 | (reg_a << 21) | (reg_b << 16));
            out.push(0x0000_0000);
            out.push(fail_jump);
            out.push(0x0000_0000);
        };
        let load_imm = |out: &mut Vec<u32>, reg: u32, val: u32| {
            out.push(0x3c00_0000 | (reg << 16) | (val >> 16)); // lui
            out.push(0x3400_0000 | (reg << 21) | (reg << 16) | (val & 0xffff)); // ori
        };

        // $s0 = 0xb000_2000 (Cart ROM payload), $s1 = 0xa460_0000 (PI regs)
        // $s2 = 0xdead_beef, $s3 = 0x1111_2222, $s4 = 0x1234_5678 (ROM[0x2000])
        // $s5 = PI_STATUS_IO_BUSY (2), $s6 = 0
        load_imm(&mut boot, 16, 0xb000_2000);
        load_imm(&mut boot, 17, 0xa460_0000);
        load_imm(&mut boot, 18, 0xdead_beef);
        load_imm(&mut boot, 19, 0x1111_2222);
        load_imm(&mut boot, 20, 0x1234_5678);
        load_imm(&mut boot, 21, PI_STATUS_IO_BUSY);
        load_imm(&mut boot, 22, 0);

        // 1. Direct write latches 0xdead_beef; PI_STATUS reads PI_STATUS_IO_BUSY.
        boot.push(0xae12_0000); // sw $s2, 0($s0)
        boot.push(0x8e28_0010); // lw $t0, 0x10($s1)  (PI_STATUS)
        emit_assert_eq_reg(&mut boot, 8, 21);

        // 2. Second write while busy is ignored; first write stays latched.
        boot.push(0xae13_0004); // sw $s3, 4($s0)

        // 3. Cross-address immediate cart read returns first latched word and clears IO_BUSY.
        boot.push(0x8e08_0008); // lw $t0, 8($s0)
        emit_assert_eq_reg(&mut boot, 8, 18);
        boot.push(0x8e28_0010); // lw $t0, 0x10($s1)  (PI_STATUS == 0)
        emit_assert_eq_reg(&mut boot, 8, 22);
        boot.push(0x8e08_0000); // lw $t0, 0($s0)     (actual ROM word 0x1234_5678)
        emit_assert_eq_reg(&mut boot, 8, 20);

        // 4. PI_STATUS_RESET (0x01) clears a latched cart write.
        boot.push(0xae13_0000); // sw $s3, 0($s0)
        boot.push(0x8e28_0010); // lw $t0, 0x10($s1)  (IO_BUSY)
        emit_assert_eq_reg(&mut boot, 8, 21);
        boot.push(0x2409_0001); // addiu $t1, $zero, 1 (PI_STATUS_RESET)
        boot.push(0xae29_0010); // sw $t1, 0x10($s1)
        boot.push(0x8e28_0010); // lw $t0, 0x10($s1)  (PI_STATUS == 0)
        emit_assert_eq_reg(&mut boot, 8, 22);
        boot.push(0x8e08_0000); // lw $t0, 0($s0)     (ROM word, not 0x1111_2222)
        emit_assert_eq_reg(&mut boot, 8, 20);

        // 5. Expiry after > 194 retired instructions clears IO_BUSY and restores ROM read.
        boot.push(0xae12_0000); // sw $s2, 0($s0)
        boot.push(0x2409_0050); // addiu $t1, $zero, 80 (80 * 3 = 240 > 194 insts)
        boot.push(0x2529_ffff); // loop: addiu $t1, $t1, -1
        boot.push(0x1520_fffe); // bne $t1, $zero, loop
        boot.push(0x0000_0000); // nop
        boot.push(0x8e28_0010); // lw $t0, 0x10($s1)  (PI_STATUS == 0)
        emit_assert_eq_reg(&mut boot, 8, 22);
        boot.push(0x8e08_0000); // lw $t0, 0($s0)     (ROM word)
        emit_assert_eq_reg(&mut boot, 8, 20);

        // 6. Verify retail Domain 1 BSD timing readback from ROM header 0x8037_1240.
        boot.push(0x8e28_0014); // lw $t0, 0x14($s1)  (PI_DOM1_LAT == 0x40)
        load_imm(&mut boot, 9, 0x40);
        emit_assert_eq_reg(&mut boot, 8, 9);

        // Materialize and call captured payload at 0x8020_0000 so capture succeeds.
        boot.push(0x03e0_b825); // or $s7, $ra, $zero
        boot.extend(pi_transfer(0x0020_0000, 0x1000_2010, 12, PI_WR_LEN));
        boot.extend_from_slice(&[
            0x0c08_0000, // jal 0x8020_0000
            0x0000_0000, // nop
            0x02e0_f825, // or $ra, $s7, $zero
            0x03e0_0008, // jr $ra
            0x0000_0000, // nop
        ]);

        let payload = [
            0x1234_5678u32, // ROM 0x2000: test sentinel
            0x9abc_def0,    // ROM 0x2004
            0x5555_aaaa,    // ROM 0x2008
            0x0000_0000,    // ROM 0x200c
            0x2402_002a,    // ROM 0x2010: addiu $v0, $zero, 42
            0x03e0_0008,    // ROM 0x2014: jr $ra
            0x0000_0000,    // ROM 0x2018: nop
        ];
        let rom = rom_with_boot_and_payload(&boot, &payload);
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(8_192),
        )
        .expect("PI cart write latch parity checks must all pass");
        assert_eq!(receipt.banks.len(), 1);
        assert_eq!(receipt.banks[0].va_start, 0x8020_0000);
    }

    #[test]
    fn w3_ai_two_slot_fifo_and_interrupt_parity() {
        // Direct unit assertions on CaptureAiState:
        let mut ai = CaptureAiState::new(BootCaptureViCadenceV2::Legacy33600);
        ai.write_dacrate(1520, 0);
        ai.write_control(1, 0);
        assert_eq!(ai.status(), AI_STATUS_ENABLED);
        assert_eq!(ai.remaining_len(0), 0);

        // Slot 0 enqueue: BUSY, not FULL.
        assert!(!ai.enqueue(0x40, 10));
        assert_eq!(ai.status(), AI_STATUS_ENABLED | AI_STATUS_BUSY);
        assert_eq!(ai.remaining_len(10), 0x40);
        let first_deadline = ai.current.unwrap().deadline;
        assert!(first_deadline > 10);

        // Mid-transfer AI_LEN countdown reads back strictly less than 0x40 and 8-aligned.
        let mid = 10 + (first_deadline - 10) / 2;
        let mid_len = ai.remaining_len(mid);
        assert!(mid_len > 0 && mid_len < 0x40 && mid_len.is_multiple_of(8));

        // Slot 1 enqueue: BUSY | FULL (bit 31 set => signed < 0).
        assert!(!ai.enqueue(0x80, mid));
        assert_eq!(ai.status(), AI_STATUS_ENABLED | AI_STATUS_BUSY | AI_STATUS_FULL);
        assert!((ai.status() as i32) < 0);
        assert!(ai.fifo_full());

        // 3rd enqueue while FULL is ignored.
        assert!(!ai.enqueue(0x20, mid));
        assert_eq!(ai.queued, Some(0x80));

        // Retire slot 0 -> MI_INTR_AI raised, slot 1 promoted, FULL clears while BUSY stays.
        assert!(!ai.advance(first_deadline - 1));
        assert!(ai.advance(first_deadline));
        assert_eq!(ai.status(), AI_STATUS_ENABLED | AI_STATUS_BUSY);
        assert_eq!(ai.remaining_len(first_deadline), 0x80);

        // Retire slot 1 -> MI_INTR_AI raised again, FIFO empty, AI_LEN == 0.
        let second_deadline = ai.current.unwrap().deadline;
        assert!(ai.advance(second_deadline));
        assert_eq!(ai.status(), AI_STATUS_ENABLED);
        assert_eq!(ai.remaining_len(second_deadline), 0);

        // End-to-end deterministic boot-capture ROM test exercising MMIO reads/writes,
        // `slti $v0, $v0, 0` (AI_STATUS_FULL), AI_LEN countdown, MI_INTR_AI, and determinism.
        let fail_jump = 0x080c_0000u32; // j 0x8030_0000 (unwritten -> loud trap)
        let mut boot: Vec<u32> = Vec::new();
        let emit_assert_eq_reg = |out: &mut Vec<u32>, reg_a: u32, reg_b: u32| {
            out.push(0x1000_0003 | (reg_a << 21) | (reg_b << 16));
            out.push(0x0000_0000);
            out.push(fail_jump);
            out.push(0x0000_0000);
        };
        let load_imm = |out: &mut Vec<u32>, reg: u32, val: u32| {
            out.push(0x3c00_0000 | (reg << 16) | (val >> 16));
            out.push(0x3400_0000 | (reg << 21) | (reg << 16) | (val & 0xffff));
        };

        // $s0 = 0xa450_0000 (AI regs), $s1 = 0xa430_0000 (MI regs)
        load_imm(&mut boot, 16, 0xa450_0000);
        load_imm(&mut boot, 17, 0xa430_0000);

        // Configure AI_DACRATE = 1520, AI_BITRATE = 15, AI_CONTROL = 1, clear MI_INTR_AI.
        load_imm(&mut boot, 8, 1520);
        boot.push(0xae08_0010); // sw $t0, 0x10($s0) (AI_DACRATE)
        load_imm(&mut boot, 8, 15);
        boot.push(0xae08_0014); // sw $t0, 0x14($s0) (AI_BITRATE)
        load_imm(&mut boot, 8, 1);
        boot.push(0xae08_0008); // sw $t0, 0x08($s0) (AI_CONTROL)
        boot.push(0xae00_000c); // sw $zero, 0x0c($s0) (AI_STATUS clear MI_INTR_AI)

        // Enqueue buffer 1 (len = 0x40): expect ENABLED | BUSY (not FULL).
        load_imm(&mut boot, 8, 0x0010_0000);
        boot.push(0xae08_0000); // sw $t0, 0x00($s0) (AI_DRAM_ADDR)
        load_imm(&mut boot, 8, 0x0040);
        boot.push(0xae08_0004); // sw $t0, 0x04($s0) (AI_LEN)
        boot.push(0x8e08_000c); // lw $t0, 0x0c($s0) (AI_STATUS)
        load_imm(&mut boot, 9, AI_STATUS_ENABLED | AI_STATUS_BUSY);
        emit_assert_eq_reg(&mut boot, 8, 9);

        // Enqueue buffer 2 (len = 0x40): expect ENABLED | BUSY | FULL (slti < 0 == 1).
        load_imm(&mut boot, 8, 0x0010_0040);
        boot.push(0xae08_0000); // sw $t0, 0x00($s0)
        load_imm(&mut boot, 8, 0x0040);
        boot.push(0xae08_0004); // sw $t0, 0x04($s0)
        boot.push(0x8e08_000c); // lw $t0, 0x0c($s0) (AI_STATUS)
        load_imm(&mut boot, 9, AI_STATUS_ENABLED | AI_STATUS_BUSY | AI_STATUS_FULL);
        emit_assert_eq_reg(&mut boot, 8, 9);
        boot.push(0x290a_0000); // slti $t2, $t0, 0  (FULL bit 31 => 1)
        load_imm(&mut boot, 9, 1);
        emit_assert_eq_reg(&mut boot, 10, 9);

        // Attempt 3rd enqueue while FULL: AI_DRAM_ADDR must remain 0x0010_0040.
        load_imm(&mut boot, 8, 0x0010_0080);
        boot.push(0xae08_0000); // sw $t0, 0x00($s0) (ignored while FULL)
        boot.push(0x8e08_0000); // lw $t0, 0x00($s0)
        load_imm(&mut boot, 9, 0x0010_0040);
        emit_assert_eq_reg(&mut boot, 8, 9);

        // Poll AI_STATUS until FULL clears (slot 0 retires, slot 1 promoted).
        boot.push(0x8e08_000c); // wait_full: lw $t0, 0x0c($s0)
        boot.push(0x0500_fffe); // bltz $t0, wait_full
        boot.push(0x0000_0000); // nop

        // MI_INTR must have MI_INTR_AI (0x04) set after slot 0 retired.
        boot.push(0x8e28_0008); // lw $t0, 0x08($s1) (MI_INTR)
        boot.push(0x3108_0004); // andi $t0, $t0, MI_INTR_AI
        load_imm(&mut boot, 9, MI_INTR_AI);
        emit_assert_eq_reg(&mut boot, 8, 9);
        boot.push(0xae00_000c); // sw $zero, 0x0c($s0) (ack MI_INTR_AI)

        // Spin briefly and verify AI_LEN counts down strictly below 0x40.
        boot.push(0x240b_0064); // addiu $t3, $zero, 100
        boot.push(0x256b_ffff); // spin: addiu $t3, $t3, -1
        boot.push(0x1560_fffe); // bne $t3, $zero, spin
        boot.push(0x0000_0000); // nop
        boot.push(0x8e08_0004); // lw $t0, 0x04($s0) (AI_LEN)
        boot.push(0x290a_0040); // slti $t2, $t0, 0x40 (must be < 0x40)
        load_imm(&mut boot, 9, 1);
        emit_assert_eq_reg(&mut boot, 10, 9);

        // Poll AI_STATUS until BUSY clears (slot 1 retires).
        load_imm(&mut boot, 11, AI_STATUS_BUSY);
        boot.push(0x8e08_000c); // wait_busy: lw $t0, 0x0c($s0)
        boot.push(0x010b_4024); // and $t0, $t0, $t3 (BUSY)
        boot.push(0x1500_fffd); // bne $t0, $zero, wait_busy
        boot.push(0x0000_0000); // nop

        // Verify MI_INTR_AI raised again and AI_LEN == 0.
        boot.push(0x8e28_0008); // lw $t0, 0x08($s1)
        boot.push(0x3108_0004); // andi $t0, $t0, MI_INTR_AI
        load_imm(&mut boot, 9, MI_INTR_AI);
        emit_assert_eq_reg(&mut boot, 8, 9);
        boot.push(0x8e08_0004); // lw $t0, 0x04($s0)
        emit_assert_eq_reg(&mut boot, 8, 0);

        // Materialize and call captured payload at 0x8020_0000.
        boot.push(0x03e0_b825); // or $s7, $ra, $zero
        boot.extend(pi_transfer(0x0020_0000, 0x1000_2000, 12, PI_WR_LEN));
        boot.extend_from_slice(&[
            0x0c08_0000, // jal 0x8020_0000
            0x0000_0000, // nop
            0x02e0_f825, // or $ra, $s7, $zero
            0x03e0_0008, // jr $ra
            0x0000_0000, // nop
        ]);

        let payload = [
            0x2402_002au32, // addiu $v0, $zero, 42
            0x03e0_0008,    // jr $ra
            0x0000_0000,    // nop
        ];
        let rom = rom_with_boot_and_payload(&boot, &payload);
        let config = BootCaptureConfigV1::stop_at_first_launch(16_384);
        let r1 = run_deterministic_boot_capture(&rom, config)
            .expect("AI 2-slot FIFO parity test must pass (run 1)");
        let r2 = run_deterministic_boot_capture(&rom, config)
            .expect("AI 2-slot FIFO parity test must pass (run 2)");
        assert_eq!(r1, r2, "AI FIFO boot capture must be bit-exact deterministic");
        assert_eq!(r1.banks.len(), 1);
        assert_eq!(r1.banks[0].va_start, 0x8020_0000);
    }

    #[test]
    fn boot_input_schedule_v1_port0_cadence_is_deterministic_and_closed() {
        // Neutral is always all-zero regardless of VI field.
        for field in [0, 59, 60, 61, 90, 300, 10_000] {
            assert_eq!(BootInputScheduleV1::Neutral.port0_read_data_response(field), [0; 4]);
        }

        // TitleAdvanceV1: neutral warm-up for fields 0..60.
        for field in 0..60 {
            assert_eq!(
                BootInputScheduleV1::TitleAdvanceV1.port0_read_data_response(field),
                [0; 4],
                "field {field} must be neutral warm-up"
            );
        }
        // Slot 0 (fields 60..64): START (0x1000), then neutral until field 90.
        for field in 60..64 {
            assert_eq!(
                BootInputScheduleV1::TitleAdvanceV1.port0_read_data_response(field),
                [0x10, 0x00, 0, 0]
            );
        }
        assert_eq!(
            BootInputScheduleV1::TitleAdvanceV1.port0_read_data_response(64),
            [0; 4]
        );
        // Slot 1 (fields 90..94): A (0x8000).
        for field in 90..94 {
            assert_eq!(
                BootInputScheduleV1::TitleAdvanceV1.port0_read_data_response(field),
                [0x80, 0x00, 0, 0]
            );
        }
        // Slot 8 (fields 300..304): B (0x4000) after the initial 8 START/A cadence slots.
        for field in 300..304 {
            assert_eq!(
                BootInputScheduleV1::TitleAdvanceV1.port0_read_data_response(field),
                [0x40, 0x00, 0, 0]
            );
        }
        // Slot 9 (fields 330..360): full neutral pause before repeating START at field 360.
        for field in 330..360 {
            assert_eq!(
                BootInputScheduleV1::TitleAdvanceV1.port0_read_data_response(field),
                [0; 4]
            );
        }
        assert_eq!(
            BootInputScheduleV1::TitleAdvanceV1.port0_read_data_response(360),
            [0x10, 0x00, 0, 0]
        );
    }

    fn two_button_rom(second: u16) -> NormalizedRom {
        let mut raw = vec![0u8; 0x3000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, 0x8000_0400);
        let boot_words: &[u32] = &[
            0x3c10_8010, // lui   $s0, 0x8010 (request frame VA)
            0x3611_0040, // ori   $s1, $s0, 0x0040 (response frame VA)
            0x3c12_a480, // lui   $s2, 0xa480 (SI base)
            0x3c08_0104, // lui   $t0, 0x0104
            0x3508_01ff, // ori   $t0, $t0, 0x01ff (tx=1, rx=4, cmd=1, rx0=0xff)
            0xae08_0000, // sw    $t0, 0($s0)
            0x3c08_ffff, // lui   $t0, 0xffff
            0x3508_fffe, // ori   $t0, $t0, 0xfffe (rx1..3, end=0xfe)
            0xae08_0004, // sw    $t0, 4($s0)
            0x2408_0001, // addiu $t0, $zero, 1
            0xae08_003c, // sw    $t0, 0x3c($s0) (PIF control = 0x01)
            0x3c13_0010, // lui   $s3, 0x0010 (request phys)
            0x3674_0040, // ori   $s4, $s3, 0x0040 (response phys)
            0x3c15_1fc0, // lui   $s5, 0x1fc0
            0x36b5_07c0, // ori   $s5, $s5, 0x07c0 (PIF RAM phys)
            0xae53_0000, // sw    $s3, 0($s2) (SI_DRAM_ADDR)
            0xae55_0010, // sw    $s5, 0x10($s2) (DramToPif)
            // Wait loop 1: poll until button_hi == 0x10 (START)
            0x2409_0200, // addiu $t1, $zero, 512
            0x1520_ffff, // bne   $t1, $zero, -1
            0x2529_ffff, // addiu $t1, $t1, -1
            0xae54_0000, // sw    $s4, 0($s2) (SI_DRAM_ADDR)
            0xae55_0004, // sw    $s5, 4($s2) (PifToDram)
            0x922a_0003, // lbu   $t2, 3($s1) (button_hi)
            0x240b_0010, // addiu $t3, $zero, 0x10 (START)
            0x154b_fff8, // bne   $t2, $t3, -8
            0x0000_0000, // nop
            // Wait loop 2: poll until the second button
            0x2409_0200, // addiu $t1, $zero, 512
            0x1520_ffff, // bne   $t1, $zero, -1
            0x2529_ffff, // addiu $t1, $t1, -1
            0xae54_0000, // sw    $s4, 0($s2)
            0xae55_0004, // sw    $s5, 4($s2)
            0x922a_0003, // lbu   $t2, 3($s1)
            0x240b_0000 | u32::from(second >> 8),
            0x154b_fff8, // bne   $t2, $t3, -8
            0x0000_0000, // nop
            // PI DMA payload from ROM 0x2000 to RDRAM 0x8020_0000 (12 bytes)
            0x3c0c_a460, // lui   $t4, 0xa460
            0x3c0d_0020, // lui   $t5, 0x0020
            0xad8d_0000, // sw    $t5, 0($t4) (PI_DRAM_ADDR)
            0x3c0d_1000, // lui   $t5, 0x1000
            0x35ad_2000, // ori   $t5, $t5, 0x2000
            0xad8d_0004, // sw    $t5, 4($t4) (PI_CART_ADDR)
            0x240d_000b, // addiu $t5, $zero, 11 (12 bytes)
            0xad8d_000c, // sw    $t5, 0x0c($t4) (PI_WR_LEN)
            0x0808_0000, // j     0x8020_0000
            0x0000_0000, // nop
        ];
        for (i, &w) in boot_words.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + i * 4, w);
        }
        let payload_words: [u32; 3] = [
            0x2402_002a, // addiu $v0, $zero, 42
            0x03e0_0008, // jr    $ra
            0x0000_0000, // nop
        ];
        for (i, &w) in payload_words.iter().enumerate() {
            put_u32(&mut raw, 0x2000 + i * 4, w);
        }
        normalize(&raw).unwrap()
    }

    #[test]
    fn menu_navigation_only_captures_the_callback_that_ran() {
        let run = |index: u8, source: u32, clobber: bool| {
            let mut boot = vec![
                0x03e0_8025, // preserve return in s0
                0x3c08_8000,
                0x8d09_0500, // copy two callback pointers to the stack
                0x8d0a_0504,
                0xafa9_0010,
                0xafaa_0014,
                if clobber { 0xafa9_0014 } else { 0 },
                0x240b_0000 | u32::from(index),
                0x2d6c_0002, // sltiu t4,t3,2
                0x1180_0006, // out of bounds returns
                0x000b_5880,
                0x03ab_5821,
                0x8d79_0010,
                0x0320_f809, // jalr t9
                0,
                0,
                0x0200_0008, // 0x440: return without PI
                0,
            ];
            boot.extend(load_and_call(0)); // 0x448: load and execute
            boot.extend([0x0200_0008, 0]);
            boot.resize(64, 0);
            boot.extend([0x8000_0440, source]);
            let rom = rom_with_boot_and_payload(&boot, &[returns(1), 0x03e0_0008, 0]);
            run_deterministic_boot_capture(
                &rom,
                BootCaptureConfigV1::complete_modeled_tasks(128)
                    .with_input_schedule(BootInputScheduleV1::MenuNavigateV1),
            )
        };
        let loader = 0x8000_0448;
        let receipt = run(1, loader, false).unwrap();
        assert_eq!(receipt.banks[0].seed_roots, [SLOT]);
        for result in [
            run(0, loader, false),
            run(2, loader, false),
            run(255, loader, false),
            run(1, loader, true),
            run(1, 0x8000_0440, false),
        ] {
            assert_eq!(result, Err(BootCaptureError::NoCapturedBanks));
        }
    }

    #[test]
    fn menu_navigation_guard_mutation_cannot_hide_an_unbacked_call() {
        let run = |guard: u32| {
            let check = vec![
                0x3c08_8030,
                0x8d09_0000,
                0x1120_0003, // skip the call only on zero
                0,
                0x0c08_0000,
                0,
            ];
            let mutate = vec![0x3c08_a030, 0x2409_0000 | guard, 0xad09_0000];
            run_deterministic_boot_capture(
                &slot_rom(&[check.clone(), mutate, check]),
                BootCaptureConfigV1::complete_modeled_tasks(128)
                    .with_input_schedule(BootInputScheduleV1::MenuConfirmV1),
            )
        };
        assert_eq!(run(0), Err(BootCaptureError::NoCapturedBanks));
        for guard in [1, 2] {
            assert!(matches!(
                run(guard),
                Err(BootCaptureError::ExecutedUnwrittenRdram { pc: SLOT, .. })
            ));
        }
    }

    #[test]
    fn menu_navigation_cached_pointer_cannot_supply_code() {
        let run = |steps: &[Vec<u32>]| {
            run_deterministic_boot_capture(
                &slot_rom(steps),
                BootCaptureConfigV1::complete_modeled_tasks(256)
                    .with_input_schedule(BootInputScheduleV1::MenuConfirmV1),
            )
        };
        // Cache the allocation result through KSEG1 and test it through KSEG0.
        let cache = |high| vec![0x3c08_a030, 0x3c09_0000 | high, 0xad09_0000];
        let use_cache = vec![
            0x3c08_8030,
            0x8d19_0000,
            0x1320_0003,
            0,
            0x0320_f809,
            0,
        ];
        assert_eq!(
            run(&[cache(0), use_cache.clone()]),
            Err(BootCaptureError::NoCapturedBanks)
        );
        assert!(matches!(
            run(&[cache(SLOT >> 16), use_cache.clone()]),
            Err(BootCaptureError::ExecutedUnwrittenRdram { .. })
        ));
        let receipt = run(&[
            load_and_call(0),
            cache(SLOT >> 16),
            use_cache.clone(),
            cache(0),
            use_cache.clone(),
            load_and_call(1),
            cache(SLOT >> 16),
            use_cache,
        ])
        .unwrap();
        assert_eq!(
            slot_images(&receipt),
            [("boot_capture_80200000", 0, 1), ("boot_capture_80200000_g1", 1, 2)]
        );
    }

    #[test]
    fn menu_navigation_pulses_release_and_repeat() {
        use BootInputScheduleV1::{MenuConfirmV1, MenuNavigateV1};
        let start = [0x10, 0, 0, 0];
        let a = [0x80, 0, 0, 0];
        let down = [4, 0, 0, 0xb0];
        for (schedule, cycle) in [
            (MenuConfirmV1, &[start, a, a, a][..]),
            (MenuNavigateV1, &[start, a, down, a, a, a][..]),
        ] {
            for field in 0..400 {
                let expected = if field < 60 || (field - 60) % 24 >= 8 {
                    [0; 4]
                } else {
                    cycle[((field - 60) / 24) as usize % cycle.len()]
                };
                assert_eq!(schedule.port0_read_data_response(field), expected);
            }
        }
    }

    #[test]
    fn menu_navigation_replay_requires_the_observed_button_and_complete_transfer() {
        use BootInputScheduleV1::{MenuConfirmV1, MenuNavigateV1};
        let rom = two_button_rom(N64_DPAD_DOWN);
        let cfg = BootCaptureConfigV1::complete_modeled_tasks(4_000_000)
            .with_input_schedule(MenuNavigateV1);
        let receipt = run_deterministic_boot_capture(&rom, cfg).unwrap();
        assert_eq!(receipt.schema, BOOT_CAPTURE_RECEIPT_SCHEMA_V2);
        assert!(receipt.requires_guarded_catalog_admission());
        assert_eq!(receipt.banks[0].seed_roots, [SLOT]);
        assert_eq!(admit(&rom, &receipt), Ok(1));
        let mut forged = receipt.clone();
        forged.input_schedule = MenuConfirmV1;
        assert_eq!(admit(&rom, &forged), Err(BootCaptureError::NoCapturedBanks));
        let mut short = cfg;
        short.instruction_budget = receipt.retired_instructions - 6;
        assert_eq!(
            run_deterministic_boot_capture(&rom, short),
            Err(BootCaptureError::NoCapturedBanks)
        );
    }

    #[test]
    fn title_advance_v1_unlocks_synthetic_pif_title_loop_and_binds_v2_receipt_and_evaluator() {
        let rom = two_button_rom(N64_BUTTON_A);
        let budget = 3_500_000;

        // 1. Neutral fails with NoCapturedBanks (never receives Start/A).
        assert_eq!(
            run_deterministic_boot_capture(&rom, BootCaptureConfigV1::complete_modeled_tasks(budget)),
            Err(BootCaptureError::NoCapturedBanks)
        );

        // 2. TitleAdvanceV1 unlocks the bank, passes two-run equality, and emits V2 schema.
        let v2_config = BootCaptureConfigV1::complete_modeled_tasks(budget)
            .with_input_schedule(BootInputScheduleV1::TitleAdvanceV1);
        let receipt = run_deterministic_boot_capture(&rom, v2_config).unwrap();
        assert_eq!(receipt.schema, BOOT_CAPTURE_RECEIPT_SCHEMA_V2);
        assert_eq!(receipt.input_schedule, BootInputScheduleV1::TitleAdvanceV1);
        assert_eq!(receipt.superseded_banks, 0);
        assert!(!receipt.is_generational());
        assert!(
            receipt.requires_guarded_catalog_admission(),
            "non-neutral receipts must always require guarded catalog admission"
        );
        assert_eq!(receipt.banks.len(), 1);
        assert_eq!(receipt.banks[0].va_start, 0x8020_0000);
        assert_eq!(receipt.banks[0].va_end, 0x8020_000c);
        assert!(
            receipt.retired_instructions
                >= 90 * BootCaptureViCadenceV2::Legacy33600.instructions_per_vi_field()
        );

        // JSON wire contains explicit `input_schedule: "title_advance_v1"`.
        let wire: serde_json::Value = serde_json::to_value(&receipt).unwrap();
        assert_eq!(wire["schema"], BOOT_CAPTURE_RECEIPT_SCHEMA_V2);
        assert_eq!(wire["input_schedule"], "title_advance_v1");

        // 3. Fail-closed tamper checks on schema and input_schedule.
        let mut downgraded_schema = receipt.clone();
        downgraded_schema.schema = BOOT_CAPTURE_RECEIPT_SCHEMA_V1.to_owned();
        assert!(matches!(
            validate_boot_capture_receipt(&downgraded_schema, &rom),
            Err(BootCaptureError::InconsistentInputScheduleSchema { .. })
        ));

        let mut stripped_schedule_json = wire.clone();
        stripped_schedule_json
            .as_object_mut()
            .unwrap()
            .remove("input_schedule");
        let stripped_schedule: BootCaptureReceiptV1 =
            serde_json::from_value(stripped_schedule_json).unwrap();
        assert!(matches!(
            validate_boot_capture_receipt(&stripped_schedule, &rom),
            Err(BootCaptureError::InconsistentInputScheduleSchema { .. })
        ));

        let mut forged_v1 = receipt.clone();
        forged_v1.schema = BOOT_CAPTURE_RECEIPT_SCHEMA_V1.to_owned();
        forged_v1.input_schedule = BootInputScheduleV1::Neutral;
        let mut forged_facts = FactDb::new();
        seed_synthetic_boot_bank_facts(&mut forged_facts);
        assert_eq!(
            admit_boot_capture_receipt(&rom, &mut forged_facts, &forged_v1),
            Err(BootCaptureError::NoCapturedBanks)
        );

        // 4. Admission emits MaterializationEvaluatorV1::DeterministicBootCaptureV2
        //    and rejects V2 evaluator tampered to Neutral.
        let mut facts = FactDb::new();
        seed_synthetic_boot_bank_facts(&mut facts);
        let admitted = admit_boot_capture_receipt(&rom, &mut facts, &receipt).unwrap();
        assert_eq!(admitted.len(), 1);
        assert_eq!(
            admitted[0].evaluator,
            MaterializationEvaluatorV1::DeterministicBootCaptureV2 {
                instruction_budget: budget,
                rsp_launch_policy: RspLaunchPolicyV1::CompleteModeledTasks,
                input_schedule: BootInputScheduleV1::TitleAdvanceV1,
                vi_cadence: BootCaptureViCadenceV2::Legacy33600,
                physical_start: 0x0020_0000,
                byte_len: 12,
                generation: 0,
            }
        );

        let bad_v2_neutral_eval = MaterializationEvaluatorV1::DeterministicBootCaptureV2 {
            instruction_budget: budget,
            rsp_launch_policy: RspLaunchPolicyV1::CompleteModeledTasks,
            input_schedule: BootInputScheduleV1::Neutral,
            vi_cadence: BootCaptureViCadenceV2::Legacy33600,
            physical_start: 0x0020_0000,
            byte_len: 12,
            generation: 0,
        };
        assert!(
            evaluate_materialized_image_with_cache_v1(
                &rom,
                &facts,
                &admitted[0].source,
                &bad_v2_neutral_eval,
                MaterializedImageLimitsV1::default(),
                None,
            )
            .is_err()
        );
    }

    #[test]
    fn neutral_receipt_omits_input_schedule_and_keeps_v1_schema_and_evaluator() {
        let mut raw = vec![0u8; 0x3000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, 0x8000_0400);
        let boot_words: &[u32] = &[
            0x3c0c_a460, // lui   $t4, 0xa460
            0x3c0d_0020, // lui   $t5, 0x0020
            0xad8d_0000, // sw    $t5, 0($t4)
            0x3c0d_1000, // lui   $t5, 0x1000
            0x35ad_2000, // ori   $t5, $t5, 0x2000
            0xad8d_0004, // sw    $t5, 4($t4)
            0x240d_000b, // addiu $t5, $zero, 11
            0xad8d_000c, // sw    $t5, 0x0c($t4)
            0x0808_0000, // j     0x8020_0000
            0x0000_0000, // nop
        ];
        for (i, &w) in boot_words.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + i * 4, w);
        }
        for (i, &w) in [0x2402_002au32, 0x03e0_0008, 0x0000_0000].iter().enumerate() {
            put_u32(&mut raw, 0x2000 + i * 4, w);
        }
        let rom = normalize(&raw).unwrap();
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(2_048),
        )
        .unwrap();
        assert_eq!(receipt.schema, BOOT_CAPTURE_RECEIPT_SCHEMA_V1);
        assert_eq!(receipt.input_schedule, BootInputScheduleV1::Neutral);
        assert!(!receipt.requires_guarded_catalog_admission());

        let wire: serde_json::Value = serde_json::to_value(&receipt).unwrap();
        assert_eq!(wire["schema"], BOOT_CAPTURE_RECEIPT_SCHEMA_V1);
        assert!(
            wire.get("input_schedule").is_none(),
            "V1 Neutral JSON must omit input_schedule for byte-identical compatibility"
        );
        assert_eq!(receipt.vi_cadence, BootCaptureViCadenceV2::Legacy33600);
        assert!(
            wire.get("vi_cadence").is_none(),
            "V1 legacy-cadence JSON must omit vi_cadence for byte-identical compatibility"
        );

        let mut facts = FactDb::new();
        seed_synthetic_boot_bank_facts(&mut facts);
        let admitted = admit_boot_capture_receipt(&rom, &mut facts, &receipt).unwrap();
        assert_eq!(
            admitted[0].evaluator,
            MaterializationEvaluatorV1::DeterministicBootCaptureV1 {
                instruction_budget: 2_048,
                rsp_launch_policy: RspLaunchPolicyV1::StopAtFirstLaunch,
                physical_start: 0x0020_0000,
                byte_len: 12,
                generation: 0,
            }
        );
    }

    #[test]
    fn w7_in_boot_shadow_overlay_captures_trims_boot_tail_and_guards_catalog() {
        // Synthetic ROM whose 1 MiB IPL3 `boot` copy is [0x8000_0400, 0x8000_2400).
        // Resident boot code lives in [0x8000_0400, 0x8000_0460), while the
        // unexecuted tail at 0x8000_1400 holds stale data (`jal 0x805b_ec78` =
        // 0x0c16_fb1e, Expansion Pak OutsideAllMappings if decoded statically).
        // Boot PI-DMAs a real overlay from ROM 0x4000 over [0x8000_1400, 0x8000_1410)
        // and calls 0x8000_1400.
        const BOOT_START: u32 = 0x8000_0400;
        const OVERLAY_VA: u32 = 0x8000_1400;
        const OVERLAY_PA: u32 = 0x0000_1400;
        const OVERLAY_ROM: u32 = 0x4000;

        let mut boot = vec![0x03e0_8025u32]; // or $s0, $ra, $zero
        boot.extend(pi_transfer(OVERLAY_PA, 0x1000_0000 | OVERLAY_ROM, 16, PI_WR_LEN));
        boot.extend_from_slice(&[
            0x0c00_0500, // jal 0x8000_1400
            0x0000_0000, // nop
            0x0200_f825, // or $ra, $s0, $zero
            0x03e0_0008, // jr $ra
            0x0000_0000, // nop
        ]);

        let overlay_words = [
            0x2402_002au32, // addiu $v0, $zero, 42
            0x03e0_0008,    // jr $ra
            0x0000_0000,    // nop
            0x0000_0000,    // nop
        ];

        let mut raw = vec![0u8; 0x5000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, BOOT_START);
        for (idx, &w) in boot.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + idx * 4, w);
        }
        // Stale non-code tail word at VA 0x8000_1400 (ROM offset 0x2000):
        put_u32(&mut raw, 0x2000, 0x0c16_fb1e);
        put_u32(&mut raw, 0x2004, 0xdead_beef);
        for (idx, &w) in overlay_words.iter().enumerate() {
            put_u32(&mut raw, OVERLAY_ROM as usize + idx * 4, w);
        }
        let rom = normalize(&raw).unwrap();

        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(4_096),
        )
        .expect("in-boot-shadow overlay must capture cleanly");
        assert_eq!(receipt.banks.len(), 1);
        let bank = &receipt.banks[0];
        assert_eq!(bank.bank, "boot_capture_80001400");
        assert_eq!(bank.va_start, OVERLAY_VA);
        assert_eq!(bank.va_end, OVERLAY_VA + 16);
        assert_eq!(bank.physical_start, OVERLAY_PA);
        assert_eq!(bank.seed_roots, vec![OVERLAY_VA]);

        let mut facts = FactDb::new();
        let mapping = facts.insert(Fact::RomMapping {
            bank: BOOT_BANK.to_owned(),
            rom_space: RomAddressSpace::Physical,
            rom_start: 0x1000,
            rom_end: 0x5000,
            va_start: BOOT_START,
            va_end: BOOT_START + 0x4000,
        });
        facts
            .conclude(
                format!("bank:{BOOT_BANK}"),
                ProofState::Proven,
                vec![mapping],
                "test_boot",
            )
            .unwrap();
        let entry = BankAddr::new(BOOT_BANK, BOOT_START);
        let entry_fact = facts.insert(Fact::FunctionEntryClaim {
            target: entry.clone(),
            detector: CandidateDetector::HardwareEntrypoint,
            evidence: FunctionEntryEvidence::RomHeaderEntrypoint,
            proposed_state: ProofState::Proven,
        });
        facts
            .conclude(
                function_entry_subject(&entry),
                ProofState::Proven,
                vec![mapping, entry_fact],
                "test_boot_entry",
            )
            .unwrap();

        let admission = admit_boot_capture_receipt_reconciled(&rom, &mut facts, &receipt)
            .expect("in-boot-shadow capture must admit cleanly with trimmed boot");
        assert_eq!(admission.boot_trim_va_end, Some(OVERLAY_VA));
        assert_eq!(admission.admitted_banks.len(), 1);

        // Guarded GenerationTopologyV1 + BackedPrecompiledGenerationCatalogV1
        // composes trimmed `boot` [0x8000_0400, 0x8000_1400) beside the captured
        // in-boot-shadow overlay with CodeOrigin::BootCapture.
        let trimmed_len = OVERLAY_VA - BOOT_START;
        let dense_pack = crate::dense_aot_pack::build_dense_aot_pack_v1(
            &rom,
            &[crate::dense_aot_pack::DenseAotGenerationInput {
                name: BOOT_BANK,
                source_rom_start: 0x1000,
                source_rom_end: 0x1000 + trimmed_len,
                load_start: BOOT_START,
                text_start: BOOT_START,
                text_end: OVERLAY_VA,
                data_start: OVERLAY_VA,
                data_end: OVERLAY_VA,
                bss_start: OVERLAY_VA,
                bss_end: OVERLAY_VA,
            }],
        )
        .unwrap();
        let topology = crate::generation_topology::build_generation_topology_with_boot_captures_v1(
            &rom,
            &dense_pack,
            BOOT_BANK,
            b"fn64:w7-test:v1:",
            &[],
            &receipt.banks,
        )
        .expect("trimmed boot + in-boot-shadow capture must pass generation topology");
        assert_eq!(topology.immutable_prefix.va_start, BOOT_START);
        assert_eq!(topology.immutable_prefix.va_end, OVERLAY_VA);
        let catalog =
            crate::runtime_generation_catalog::build_backed_dense_generation_catalog_with_boot_captures_v1(
                &rom,
                &dense_pack,
                &topology,
                &receipt.banks,
            )
            .expect("backed generation catalog must register in-boot-shadow capture");
        assert_eq!(catalog.evidence_snapshot().generations.len(), 1);
    }

    #[test]
    fn w7_overwriting_executed_or_proven_resident_boot_code_fails_closed() {
        const BOOT_START: u32 = 0x8000_0400;

        // Case 1 (capture-time CPU overwrite + re-execution): resident `boot`
        // executes helper at 0x8000_0480 (PA 0x0480), overwrites 0x8000_0480
        // via CPU `sw` with different instruction bytes, and calls 0x8000_0480
        // again. Must fail closed with CapturedCodeOverwrittenDuringBoot.
        let mut raw = vec![0u8; 0x3000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, BOOT_START);
        let boot_overwrite_executed = [
            0x03e0_8025u32, // or $s0, $ra, $zero
            0x0c00_0120,    // jal 0x8000_0480 (executes resident boot word PA 0x0480)
            0x0000_0000,    // nop
            0x3c08_8000,    // lui $t0, 0x8000
            0x3c09_2402,    // lui $t1, 0x2402
            0x3529_0099,    // ori $t1, $t1, 0x0099 (`addiu $v0, $zero, 0x99`)
            0xad09_0480,    // sw  $t1, 0x0480($t0) (overwrites executed resident boot word!)
            0x0c00_0120,    // jal 0x8000_0480 (re-executes overwritten resident boot word!)
            0x0000_0000,    // nop
            0x0200_f825,    // or $ra, $s0, $zero
            0x03e0_0008,    // jr $ra
            0x0000_0000,    // nop
        ];
        for (idx, &w) in boot_overwrite_executed.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + idx * 4, w);
        }
        // Resident boot helper at 0x8000_0480 (ROM 0x1080):
        put_u32(&mut raw, 0x1080, 0x2402_0001); // addiu $v0, $zero, 1
        put_u32(&mut raw, 0x1084, 0x03e0_0008); // jr $ra
        put_u32(&mut raw, 0x1088, 0x0000_0000); // nop
        let rom_exec_overwrite = normalize(&raw).unwrap();
        let err = run_deterministic_boot_capture(
            &rom_exec_overwrite,
            BootCaptureConfigV1::stop_at_first_launch(4_096),
        )
        .unwrap_err();
        assert_eq!(
            err,
            BootCaptureError::CapturedCodeOverwrittenDuringBoot {
                physical_address: 0x0000_0480,
            }
        );

        // Case 1b (capture-time PI-DMA overwrite + re-execution): resident `boot`
        // executes helper at 0x8000_0480 (PA 0x0480), PI-DMAs different bytes from
        // ROM 0x2000 over PA 0x0480, and calls 0x8000_0480 again. Must fail closed
        // with CapturedCodeOverwrittenDuringBoot.
        let mut raw_dma = vec![0u8; 0x3000];
        put_u32(&mut raw_dma, 0x00, 0x8037_1240);
        put_u32(&mut raw_dma, 0x08, BOOT_START);
        let mut boot_dma_overwrite = vec![
            0x03e0_8025u32, // or $s0, $ra, $zero
            0x0c00_0120,    // jal 0x8000_0480 (executes resident boot word PA 0x0480)
            0x0000_0000,    // nop
        ];
        boot_dma_overwrite.extend(pi_transfer(0x0000_0480, 0x1000_2000, 12, PI_WR_LEN));
        boot_dma_overwrite.extend_from_slice(&[
            0x0c00_0120, // jal 0x8000_0480 (re-executes overwritten resident boot word!)
            0x0000_0000, // nop
            0x0200_f825, // or $ra, $s0, $zero
            0x03e0_0008, // jr $ra
            0x0000_0000, // nop
        ]);
        for (idx, &w) in boot_dma_overwrite.iter().enumerate() {
            put_u32(&mut raw_dma, 0x1000 + idx * 4, w);
        }
        put_u32(&mut raw_dma, 0x1080, 0x2402_0001); // addiu $v0, $zero, 1
        put_u32(&mut raw_dma, 0x1084, 0x03e0_0008); // jr $ra
        put_u32(&mut raw_dma, 0x1088, 0x0000_0000); // nop
        put_u32(&mut raw_dma, 0x2000, 0x2402_0099); // different replacement word
        put_u32(&mut raw_dma, 0x2004, 0x03e0_0008);
        put_u32(&mut raw_dma, 0x2008, 0x0000_0000);
        let rom_dma_overwrite = normalize(&raw_dma).unwrap();
        let err_dma = run_deterministic_boot_capture(
            &rom_dma_overwrite,
            BootCaptureConfigV1::stop_at_first_launch(4_096),
        )
        .unwrap_err();
        assert_eq!(
            err_dma,
            BootCaptureError::CapturedCodeOverwrittenDuringBoot {
                physical_address: 0x0000_0480,
            }
        );

        // Case 1c (data-only reuse of a finished bootstrap stub): resident `boot`
        // executes helper at 0x8000_0480, then loads and calls a disjoint payload
        // at 0x8020_0000 that reuses 0x8000_0480 for heap/framebuffer data without
        // ever re-executing 0x8000_0480. Must capture cleanly with no boot trim
        // and preserve `boot_executed_max_pa >= 0x0480`.
        let mut raw_reuse = vec![0u8; 0x3000];
        put_u32(&mut raw_reuse, 0x00, 0x8037_1240);
        put_u32(&mut raw_reuse, 0x08, BOOT_START);
        let mut boot_reuse = vec![
            0x03e0_8025u32, // or $s0, $ra, $zero
            0x0c00_0120,    // jal 0x8000_0480
            0x0000_0000,    // nop
        ];
        boot_reuse.extend(pi_transfer(0x0020_0000, 0x1000_2000, 20, PI_WR_LEN));
        boot_reuse.extend_from_slice(&[
            0x0c08_0000, // jal 0x8020_0000
            0x0000_0000, // nop
            0x0200_f825, // or $ra, $s0, $zero
            0x03e0_0008, // jr $ra
            0x0000_0000, // nop
        ]);
        for (idx, &w) in boot_reuse.iter().enumerate() {
            put_u32(&mut raw_reuse, 0x1000 + idx * 4, w);
        }
        put_u32(&mut raw_reuse, 0x1080, 0x2402_0001); // addiu $v0, $zero, 1
        put_u32(&mut raw_reuse, 0x1084, 0x03e0_0008); // jr $ra
        put_u32(&mut raw_reuse, 0x1088, 0x0000_0000); // nop
        // Payload at ROM 0x2000 -> VA 0x8020_0000 writes data over 0x8000_0480 and returns:
        let payload_reuse = [
            0x3c08_8000u32, // lui $t0, 0x8000
            0x2409_1234,    // addiu $t1, $zero, 0x1234
            0xad09_0480,    // sw $t1, 0x0480($t0) (data-only reuse of finished boot stub)
            0x03e0_0008,    // jr $ra
            0x0000_0000,    // nop
        ];
        for (idx, &w) in payload_reuse.iter().enumerate() {
            put_u32(&mut raw_reuse, 0x2000 + idx * 4, w);
        }
        let rom_reuse = normalize(&raw_reuse).unwrap();
        let reuse_receipt = run_deterministic_boot_capture(
            &rom_reuse,
            BootCaptureConfigV1::stop_at_first_launch(4_096),
        )
        .expect("data-only reuse of finished bootstrap stub must capture cleanly");
        assert_eq!(reuse_receipt.banks.len(), 1);
        assert_eq!(reuse_receipt.banks[0].va_start, 0x8020_0000);
        let mut reuse_facts = FactDb::new();
        let reuse_map = reuse_facts.insert(Fact::RomMapping {
            bank: BOOT_BANK.to_owned(),
            rom_space: RomAddressSpace::Physical,
            rom_start: 0x1000,
            rom_end: 0x3000,
            va_start: BOOT_START,
            va_end: BOOT_START + 0x2000,
        });
        reuse_facts
            .conclude(
                format!("bank:{BOOT_BANK}"),
                ProofState::Proven,
                vec![reuse_map],
                "test_boot",
            )
            .unwrap();
        let reuse_admission =
            admit_boot_capture_receipt_reconciled(&rom_reuse, &mut reuse_facts, &reuse_receipt)
                .expect("data-only reuse receipt must admit cleanly");
        assert_eq!(reuse_admission.boot_trim_va_end, None);
        assert!(
            reuse_admission
                .boot_executed_max_pa
                .is_some_and(|pa| pa >= 0x0000_0480),
            "boot_executed_max_pa must still record executed bootstrap stub PA >= 0x0480"
        );

        // Case 2 (admission-time): `boot` has an untaken conditional branch into
        // 0x8000_0480 (part of `boot`'s own CFG function). During capture the branch
        // is not taken, so 0x8000_0480 is never executed as original `boot`; then
        // `boot` overwrites 0x8000_0480 and calls it. Admission MUST fail closed
        // with GenerationalBootPhysicalAlias because trimming at 0x8000_0480 would
        // sever resident `boot`'s branch target.
        let mut raw_branch = vec![0u8; 0x3000];
        put_u32(&mut raw_branch, 0x00, 0x8037_1240);
        put_u32(&mut raw_branch, 0x08, BOOT_START);
        let boot_branch_into_target = [
            0x03e0_8025u32, // 0x8000_0400: or $s0, $ra, $zero
            0x240a_0001,    // 0x8000_0404: addiu $t2, $zero, 1
            0x1140_001d,    // 0x8000_0408: beq $t2, $zero, 0x8000_0480 (untaken branch!)
            0x0000_0000,    // 0x8000_040c: nop
            0x3c08_8000,    // 0x8000_0410: lui $t0, 0x8000
            0x3c09_2402,    // 0x8000_0414: lui $t1, 0x2402
            0x3529_0077,    // 0x8000_0418: ori $t1, $t1, 0x0077 (`addiu $v0, $zero, 0x77`)
            0xad09_0480,    // 0x8000_041c: sw  $t1, 0x0480($t0)
            0x3c09_03e0,    // 0x8000_0420: lui $t1, 0x03e0
            0x3529_0008,    // 0x8000_0424: ori $t1, $t1, 0x0008 (`jr $ra`)
            0xad09_0484,    // 0x8000_0428: sw  $t1, 0x0484($t0)
            0xad00_0488,    // 0x8000_042c: sw  $zero, 0x0488($t0) (`nop`)
            0x0c00_0120,    // 0x8000_0430: jal 0x8000_0480
            0x0000_0000,    // 0x8000_0434: nop
            0x0200_f825,    // 0x8000_0438: or $ra, $s0, $zero
            0x03e0_0008,    // 0x8000_043c: jr $ra
            0x0000_0000,    // 0x8000_0440: nop
        ];
        for (idx, &w) in boot_branch_into_target.iter().enumerate() {
            put_u32(&mut raw_branch, 0x1000 + idx * 4, w);
        }
        put_u32(&mut raw_branch, 0x1080, 0x03e0_0008); // jr $ra
        put_u32(&mut raw_branch, 0x1084, 0x0000_0000); // nop
        let rom_branch = normalize(&raw_branch).unwrap();
        let receipt = run_deterministic_boot_capture(
            &rom_branch,
            BootCaptureConfigV1::stop_at_first_launch(4_096),
        )
        .expect("capture observes untaken overwritten target");
        let mut facts = FactDb::new();
        let mapping = facts.insert(Fact::RomMapping {
            bank: BOOT_BANK.to_owned(),
            rom_space: RomAddressSpace::Physical,
            rom_start: 0x1000,
            rom_end: 0x3000,
            va_start: BOOT_START,
            va_end: BOOT_START + 0x2000,
        });
        facts
            .conclude(
                format!("bank:{BOOT_BANK}"),
                ProofState::Proven,
                vec![mapping],
                "test_boot",
            )
            .unwrap();
        let err = admit_boot_capture_receipt_reconciled(&rom_branch, &mut facts, &receipt)
            .unwrap_err();
        assert!(
            matches!(err, BootCaptureError::GenerationalBootPhysicalAlias { .. }),
            "overwriting resident boot branch target must fail closed with GenerationalBootPhysicalAlias, got {err:?}"
        );
    }

    #[test]
    fn w7_non_in_boot_shadow_anchor_does_not_grow_backward_into_boot_va() {
        // Synthetic ROM where `boot` spans [0x8000_0400, 0x8000_2400) (ROM [0x1000, 0x3000)
        // truncated by file size -> boot_copy_len = 0x2000, boot_va_end = 0x8000_2400).
        // Boot writes non-zero data right up to boot_va_end - 4 (0x8000_23f0..0x8000_2400),
        // then loads a straddling/adjacent payload starting at boot_va_end (0x8000_2400)
        // and calls 0x8000_2400. Because the executed anchor is OUTSIDE `boot_va`, span
        // growth MUST stop at boot_va_end (leaving receipt identical and boot_trim_va_end = None).
        const BOOT_START: u32 = 0x8000_0400;
        const BOOT_LEN: u32 = 0x2000;
        const BOOT_END: u32 = BOOT_START + BOOT_LEN; // 0x8000_2400

        let mut raw = vec![0u8; 0x3000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, BOOT_START);

        let boot_words = [
            0x03e0_8025u32, // or    $s0, $ra, $zero
            // Write non-zero words inside `boot`'s tail right up to boot_va_end - 4:
            0x3c08_8000, // lui   $t0, 0x8000
            0x2409_1111, // addiu $t1, $zero, 0x1111
            0xad09_23f0, // sw    $t1, 0x23f0($t0)
            0xad09_23f4, // sw    $t1, 0x23f4($t0)
            0xad09_23f8, // sw    $t1, 0x23f8($t0)
            0xad09_23fc, // sw    $t1, 0x23fc($t0)
            // Materialize executable payload right at boot_va_end (0x8000_2400):
            0x3c09_2402, // lui   $t1, 0x2402
            0x3529_002a, // ori   $t1, $t1, 0x002a (`addiu $v0, $zero, 42`)
            0xad09_2400, // sw    $t1, 0x2400($t0)
            0x3c09_03e0, // lui   $t1, 0x03e0
            0x3529_0008, // ori   $t1, $t1, 0x0008 (`jr $ra`)
            0xad09_2404, // sw    $t1, 0x2404($t0)
            0xad00_2408, // sw    $zero, 0x2408($t0) (`nop`)
            // Call 0x8000_2400 (outside boot_va):
            0x0c00_0900, // jal   0x8000_2400
            0x0000_0000, // nop
            0x0200_f825, // or    $ra, $s0, $zero
            0x03e0_0008, // jr    $ra
            0x0000_0000, // nop
        ];
        for (idx, &w) in boot_words.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + idx * 4, w);
        }
        let rom = normalize(&raw).unwrap();

        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(4_096),
        )
        .expect("adjacent non-boot payload must capture cleanly");
        assert_eq!(receipt.banks.len(), 1);
        let bank = &receipt.banks[0];
        assert_eq!(bank.bank, "boot_capture_80002400");
        assert_eq!(
            bank.va_start, BOOT_END,
            "non-in-boot-shadow anchor must not grow backward into boot_va"
        );
        assert_eq!(bank.va_end, BOOT_END + 12);
        assert_eq!(bank.physical_start, BOOT_END & 0x1fff_ffff);

        let mut facts = FactDb::new();
        let mapping = facts.insert(Fact::RomMapping {
            bank: BOOT_BANK.to_owned(),
            rom_space: RomAddressSpace::Physical,
            rom_start: 0x1000,
            rom_end: 0x1000 + BOOT_LEN,
            va_start: BOOT_START,
            va_end: BOOT_END,
        });
        facts
            .conclude(
                format!("bank:{BOOT_BANK}"),
                ProofState::Proven,
                vec![mapping],
                "test_boot",
            )
            .unwrap();
        let admission = admit_boot_capture_receipt_reconciled(&rom, &mut facts, &receipt)
            .expect("adjacent non-boot capture must admit without trimming boot");
        assert_eq!(admission.boot_trim_va_end, None);
        assert!(
            admission
                .boot_executed_max_pa
                .is_some_and(|pa| pa < (BOOT_END & 0x1fff_ffff)),
            "boot_executed_max_pa must stay inside resident boot"
        );
    }

    #[test]
    fn w7_contrast_in_boot_shadow_trims_leading_bss_and_admission_rederives_split() {
        // Verify W4's post-extraction `contrast::trim_contrast_dependent_data`
        // interacts cleanly with W7 in-boot-shadow banks: `boot` writes non-zero
        // cold-SP-derived data into [0x8000_13f0, 0x8000_1400) right before an
        // in-boot-shadow overlay at [0x8000_1400, 0x8000_1410). Contrast trimming
        // trims the fill-dependent prefix and shifts the bank to 0x8000_1400,
        // and admission + cold evaluator re-derive the exact post-contrast split
        // (`boot_trim_va_end == Some(0x8000_1400)`).
        const BOOT_START: u32 = 0x8000_0400;
        const OVERLAY_VA: u32 = 0x8000_1400;
        const OVERLAY_PA: u32 = 0x0000_1400;
        const OVERLAY_ROM: u32 = 0x4000;

        let mut boot = vec![
            0x03e0_8025u32, // or    $s0, $ra, $zero
            0x3c08_a400,    // lui   $t0, 0xa400 (SP DMEM, triggers cold_sp contrast)
            0x8d09_0000,    // lw    $t1, 0($t0) (0 canonical vs 0xa5a5_5a5a contrast)
            0x3529_0001,    // ori   $t1, $t1, 1 (non-zero in both runs so zero-prefix trim keeps it)
            0x3c0a_8000,    // lui   $t2, 0x8000
            0xad49_13f0,    // sw    $t1, 0x13f0($t2)
            0xad49_13f4,    // sw    $t1, 0x13f4($t2)
            0xad49_13f8,    // sw    $t1, 0x13f8($t2)
            0xad49_13fc,    // sw    $t1, 0x13fc($t2)
        ];
        boot.extend(pi_transfer(OVERLAY_PA, 0x1000_0000 | OVERLAY_ROM, 16, PI_WR_LEN));
        boot.extend_from_slice(&[
            0x0c00_0500, // jal   0x8000_1400
            0x0000_0000, // nop
            0x0200_f825, // or    $ra, $s0, $zero
            0x03e0_0008, // jr    $ra
            0x0000_0000, // nop
        ]);

        let overlay_words = [
            0x2402_002au32, // addiu $v0, $zero, 42
            0x03e0_0008,    // jr    $ra
            0x0000_0000,    // nop
            0x0000_0000,    // nop
        ];

        let mut raw = vec![0u8; 0x5000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, BOOT_START);
        for (idx, &w) in boot.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + idx * 4, w);
        }
        put_u32(&mut raw, 0x2000, 0x0c16_fb1e); // stale raw tail at 0x8000_1400
        for (idx, &w) in overlay_words.iter().enumerate() {
            put_u32(&mut raw, OVERLAY_ROM as usize + idx * 4, w);
        }
        let rom = normalize(&raw).unwrap();

        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(4_096),
        )
        .expect("in-boot-shadow overlay with fill-dependent leading data must trim and capture");
        assert_eq!(receipt.banks.len(), 1);
        let bank = &receipt.banks[0];
        assert_eq!(bank.bank, "boot_capture_80001400");
        assert_eq!(bank.va_start, OVERLAY_VA);
        assert_eq!(bank.va_end, OVERLAY_VA + 16);
        assert_eq!(bank.physical_start, OVERLAY_PA);

        let mut facts = FactDb::new();
        let mapping = facts.insert(Fact::RomMapping {
            bank: BOOT_BANK.to_owned(),
            rom_space: RomAddressSpace::Physical,
            rom_start: 0x1000,
            rom_end: 0x5000,
            va_start: BOOT_START,
            va_end: BOOT_START + 0x4000,
        });
        facts
            .conclude(
                format!("bank:{BOOT_BANK}"),
                ProofState::Proven,
                vec![mapping],
                "test_boot",
            )
            .unwrap();
        let entry = BankAddr::new(BOOT_BANK, BOOT_START);
        let entry_fact = facts.insert(Fact::FunctionEntryClaim {
            target: entry.clone(),
            detector: CandidateDetector::HardwareEntrypoint,
            evidence: FunctionEntryEvidence::RomHeaderEntrypoint,
            proposed_state: ProofState::Proven,
        });
        facts
            .conclude(
                function_entry_subject(&entry),
                ProofState::Proven,
                vec![mapping, entry_fact],
                "test_boot_entry",
            )
            .unwrap();

        let admission = admit_boot_capture_receipt_reconciled(&rom, &mut facts, &receipt)
            .expect("contrast-trimmed in-boot-shadow receipt must admit cleanly");
        assert_eq!(admission.boot_trim_va_end, Some(OVERLAY_VA));
        assert_eq!(admission.admitted_banks.len(), 1);

        // Cold re-derivation (no snapshot cache) must reproduce the exact trimmed bytes.
        let eval_receipt = &admission.admitted_banks[0].evaluated_receipt;
        let cold_eval = evaluate_materialized_image_with_cache_v1(
            &rom,
            &facts,
            &eval_receipt.source,
            &eval_receipt.evaluator,
            MaterializedImageLimitsV1::default(),
            None,
        )
        .expect("cold re-derivation of contrast-trimmed in-boot-shadow bank must succeed");
        assert_eq!(cold_eval.bytes(), bank.bytes.as_slice());
    }

    #[test]
    fn w7_contrast_preserves_conservative_max_boot_executed_pa() {
        // Verify that when a contrast-fill run executes a higher original `boot`
        // address than the canonical run while capturing identical non-boot banks,
        // `boot_executed_max_pa` preserves the conservative max across runs so
        // contrast-only executed `boot` words still bound downstream trims.
        const BOOT_START: u32 = 0x8000_0400;
        const HIGH_HELPER_VA: u32 = 0x8000_1800;
        const HIGH_HELPER_PA: u32 = 0x0000_1800;
        const PAYLOAD_VA: u32 = 0x8020_0000;

        let mut raw = vec![0u8; 0x3000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, BOOT_START);
        let boot_words = [
            0x03e0_8025u32, // 0x8000_0400: or    $s0, $ra, $zero
            0x3c08_a400,    // 0x8000_0404: lui   $t0, 0xa400 (cold SP DMEM)
            0x8d09_0000,    // 0x8000_0408: lw    $t1, 0($t0) (0 canonical vs non-zero contrast)
            0x1120_0002,    // 0x8000_040c: beq   $t1, $zero, 0x8000_0418 (skip helper on canonical)
            0x0000_0000,    // 0x8000_0410: nop
            0x0c00_0600,    // 0x8000_0414: jal   0x8000_1800 (runs ONLY in contrast!)
            0x0000_0000,    // 0x8000_0418: nop (also branch target)
            // Materialize identical payload at 0x8020_0000 in both runs:
            0x3c08_8020,    // lui   $t0, 0x8020
            0x3c09_2402,    // lui   $t1, 0x2402
            0x3529_002a,    // ori   $t1, $t1, 0x002a
            0xad09_0000,    // sw    $t1, 0($t0)
            0x3c09_03e0,    // lui   $t1, 0x03e0
            0x3529_0008,    // ori   $t1, $t1, 0x0008
            0xad09_0004,    // sw    $t1, 4($t0)
            0xad00_0008,    // sw    $zero, 8($t0)
            0x0c08_0000,    // jal   0x8020_0000
            0x0000_0000,    // nop
            0x0200_f825,    // or    $ra, $s0, $zero
            0x03e0_0008,    // jr    $ra
            0x0000_0000,    // nop
        ];
        for (idx, &w) in boot_words.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + idx * 4, w);
        }
        // High helper at VA 0x8000_1800 (ROM offset 0x2400):
        put_u32(&mut raw, 0x2400, 0x03e0_0008); // jr $ra
        put_u32(&mut raw, 0x2404, 0x0000_0000); // nop

        let rom = normalize(&raw).unwrap();
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(4_096),
        )
        .expect("contrast path executing higher boot helper with identical payload must capture");
        assert_eq!(receipt.banks.len(), 1);
        assert_eq!(receipt.banks[0].va_start, PAYLOAD_VA);

        let mut facts = FactDb::new();
        let mapping = facts.insert(Fact::RomMapping {
            bank: BOOT_BANK.to_owned(),
            rom_space: RomAddressSpace::Physical,
            rom_start: 0x1000,
            rom_end: 0x3000,
            va_start: BOOT_START,
            va_end: BOOT_START + 0x2000,
        });
        facts
            .conclude(
                format!("bank:{BOOT_BANK}"),
                ProofState::Proven,
                vec![mapping],
                "test_boot",
            )
            .unwrap();
        let admission = admit_boot_capture_receipt_reconciled(&rom, &mut facts, &receipt).unwrap();
        assert_eq!(admission.boot_trim_va_end, None);
        assert!(
            admission
                .boot_executed_max_pa
                .is_some_and(|pa| pa >= HIGH_HELPER_PA),
            "expected conservative max boot_executed_max_pa >= 0x{HIGH_HELPER_PA:08x} (for 0x{HIGH_HELPER_VA:08x}), got {:?}",
            admission.boot_executed_max_pa
        );
    }

    #[test]
    fn w7_in_boot_shadow_leading_non_code_trim_and_atomic_negative_controls() {
        const BOOT_START: u32 = 0x8000_0400;
        const BOOT_LEN: u32 = 0x2000;
        const BOOT_END: u32 = BOOT_START + BOOT_LEN; // 0x8000_2400
        const OVERLAY_VA: u32 = 0x8000_1400;
        const OVERLAY_PA: u32 = 0x0000_1400;

        let make_boot_facts = |extra_entry: Option<u32>| -> FactDb {
            let mut facts = FactDb::new();
            let mapping = facts.insert(Fact::RomMapping {
                bank: BOOT_BANK.to_owned(),
                rom_space: RomAddressSpace::Physical,
                rom_start: 0x1000,
                rom_end: 0x1000 + BOOT_LEN,
                va_start: BOOT_START,
                va_end: BOOT_END,
            });
            facts
                .conclude(
                    format!("bank:{BOOT_BANK}"),
                    ProofState::Proven,
                    vec![mapping],
                    "test_boot",
                )
                .unwrap();
            let entry = BankAddr::new(BOOT_BANK, BOOT_START);
            let entry_fact = facts.insert(Fact::FunctionEntryClaim {
                target: entry.clone(),
                detector: CandidateDetector::HardwareEntrypoint,
                evidence: FunctionEntryEvidence::RomHeaderEntrypoint,
                proposed_state: ProofState::Proven,
            });
            facts
                .conclude(
                    function_entry_subject(&entry),
                    ProofState::Proven,
                    vec![mapping, entry_fact],
                    "test_boot_entry",
                )
                .unwrap();
            if let Some(pc) = extra_entry {
                let target = BankAddr::new(BOOT_BANK, pc);
                let claim = facts.insert(Fact::FunctionEntryClaim {
                    target: target.clone(),
                    detector: CandidateDetector::HardwareEntrypoint,
                    evidence: FunctionEntryEvidence::RomHeaderEntrypoint,
                    proposed_state: ProofState::Proven,
                });
                facts
                    .conclude(
                        function_entry_subject(&target),
                        ProofState::Proven,
                        vec![mapping, claim],
                        "test_extra_entry",
                    )
                    .unwrap();
            }
            facts
        };

        // 1. Genuine crossing-`boot_va_end` geometry with nonzero leading data
        //    inside `boot` ([0x8000_1bf0, 0x8000_1c00)): ROM is 0x3000 bytes so
        //    `resolve_initial_boot_geometry` establishes `boot_va_end = 0x8000_2400`.
        //    Overlay spans [0x8000_1c00, 0x8000_2410) genuinely crossing 0x8000_2400.
        {
            const CROSS_VA: u32 = 0x8000_1c00;
            const CROSS_PA: u32 = 0x0000_1c00;
            const CROSS_LEN: u32 = 0x0810; // [0x8000_1c00, 0x8000_2410), crosses 0x8000_2400!
            let mut boot = vec![
                0x03e0_8025u32, // or    $s0, $ra, $zero
                0x3c08_8000,    // lui   $t0, 0x8000
                0x3c09_dead,    // lui   $t1, 0xdead
                0x3529_beef,    // ori   $t1, $t1, 0xbeef
                0xad09_1bf0,    // sw    $t1, 0x1bf0($t0) (nonzero leading data!)
                0xad09_1bf4,    // sw    $t1, 0x1bf4($t0)
                0xad09_1bf8,    // sw    $t1, 0x1bf8($t0)
                0xad09_1bfc,    // sw    $t1, 0x1bfc($t0)
            ];
            // Fill [0x8000_1c00, 0x8000_2410) contiguously via PI DMA from ROM 0x1000,
            // then patch crossing entry (0x8000_1c00 -> j 0x8000_2404) and return tail.
            boot.extend(pi_transfer(CROSS_PA, 0x1000_1000, CROSS_LEN, PI_WR_LEN));
            boot.extend_from_slice(&[
                0x3c08_8000, // lui   $t0, 0x8000
                0x3c09_0800, // lui   $t1, 0x0800
                0x3529_0901, // ori   $t1, $t1, 0x0901 (`j 0x8000_2404`)
                0xad09_1c00, // sw    $t1, 0x1c00($t0)
                0xad00_1c04, // sw    $zero, 0x1c04($t0) (`nop`)
                0x3c09_2402, // lui   $t1, 0x2402
                0x3529_0055, // ori   $t1, $t1, 0x0055 (`addiu $v0, $zero, 0x55`)
                0xad09_2404, // sw    $t1, 0x2404($t0)
                0x3c09_03e0, // lui   $t1, 0x03e0
                0x3529_0008, // ori   $t1, $t1, 0x0008 (`jr $ra`)
                0xad09_2408, // sw    $t1, 0x2408($t0)
                0xad00_240c, // sw    $zero, 0x240c($t0) (`nop`)
                0x0c00_0700, // jal   0x8000_1c00
                0x0000_0000, // nop
                0x0200_f825, // or    $ra, $s0, $zero
                0x03e0_0008, // jr    $ra
                0x0000_0000, // nop
            ]);
            let mut raw = vec![0u8; 0x3000];
            put_u32(&mut raw, 0x00, 0x8037_1240);
            put_u32(&mut raw, 0x08, BOOT_START);
            for (idx, &w) in boot.iter().enumerate() {
                put_u32(&mut raw, 0x1000 + idx * 4, w);
            }

            let rom = normalize(&raw).unwrap();
            let geometry = resolve_initial_boot_geometry(&rom).unwrap();
            let actual_boot_end = geometry.va_start + geometry.copy_len;
            assert_eq!(actual_boot_end, BOOT_END);

            let receipt = run_deterministic_boot_capture(
                &rom,
                BootCaptureConfigV1::stop_at_first_launch(4_096),
            )
            .expect("genuine crossing in-boot-shadow overlay must capture");
            assert_eq!(receipt.banks.len(), 1);
            assert_eq!(receipt.banks[0].va_start, CROSS_VA);
            assert_eq!(receipt.banks[0].va_end, CROSS_VA + CROSS_LEN);
            assert!(receipt.banks[0].va_start < actual_boot_end);
            assert!(actual_boot_end < receipt.banks[0].va_end);

            let mut facts = make_boot_facts(None);
            let admission = admit_boot_capture_receipt_reconciled(&rom, &mut facts, &receipt)
                .expect("genuine crossing in-boot-shadow overlay must admit cleanly");
            assert_eq!(admission.boot_trim_va_end, Some(CROSS_VA));
            assert!(admission.requires_guarded_catalog);
            assert_eq!(admission.admitted_banks.len(), 1);

            // 1b. Superseded-generation crossing counterpart: boot runs gen-0
            //     crossing overlay [0x8000_1c00, 0x8000_2410), then overwrites
            //     0x8000_2404 (past `boot_va_end`) with gen-1 instructions and
            //     re-executes 0x8000_1c00. Both superseded gen-0 and live gen-1
            //     must trim leading [0x8000_1bf0, 0x8000_1c00), genuinely cross
            //     `actual_boot_end`, and admit cleanly.
            let mut boot_sup = boot[..boot.len() - 3].to_vec();
            boot_sup.extend_from_slice(&[
                0x3c08_8000, // lui   $t0, 0x8000
                0x3c09_2402, // lui   $t1, 0x2402
                0x3529_0066, // ori   $t1, $t1, 0x0066 (`addiu $v0, $zero, 0x66`)
                0xad09_2404, // sw    $t1, 0x2404($t0) (supersedes gen-0!)
                0x0c00_0700, // jal   0x8000_1c00 (runs gen-1!)
                0x0000_0000, // nop
                0x0200_f825, // or    $ra, $s0, $zero
                0x03e0_0008, // jr    $ra
                0x0000_0000, // nop
            ]);
            let mut raw_sup = vec![0u8; 0x3000];
            put_u32(&mut raw_sup, 0x00, 0x8037_1240);
            put_u32(&mut raw_sup, 0x08, BOOT_START);
            for (idx, &w) in boot_sup.iter().enumerate() {
                put_u32(&mut raw_sup, 0x1000 + idx * 4, w);
            }
            let rom_sup = normalize(&raw_sup).unwrap();
            assert_eq!(resolve_initial_boot_geometry(&rom_sup).unwrap(), geometry);
            let sup_receipt = run_deterministic_boot_capture(
                &rom_sup,
                BootCaptureConfigV1::stop_at_first_launch(4_096),
            )
            .expect("superseded crossing in-boot-shadow overlay must capture");
            assert_eq!(sup_receipt.superseded_banks, 1);
            assert_eq!(sup_receipt.banks.len(), 2);
            for bank in &sup_receipt.banks {
                assert_eq!(bank.va_start, CROSS_VA);
                assert_eq!(bank.va_end, CROSS_VA + CROSS_LEN);
                assert!(bank.va_start < actual_boot_end && actual_boot_end < bank.va_end);
            }
            let mut sup_facts = make_boot_facts(None);
            let sup_admission =
                admit_boot_capture_receipt_reconciled(&rom_sup, &mut sup_facts, &sup_receipt)
                    .expect("superseded crossing in-boot-shadow overlay must admit cleanly");
            assert_eq!(sup_admission.boot_trim_va_end, Some(CROSS_VA));
            assert!(sup_admission.requires_guarded_catalog);
            assert_eq!(sup_admission.admitted_banks.len(), 2);
        }

        // 2. Wholly-contained-within-boot geometry + nonzero leading data +
        //    independent outside-boot bank at 0x8020_0000.
        {
            const OVERLAY_ROM: u32 = 0x4000;
            const OUTSIDE_VA: u32 = 0x8020_0000;
            const OUTSIDE_PA: u32 = 0x0020_0000;
            const OUTSIDE_ROM: u32 = 0x4200;
            let mut boot = vec![
                0x03e0_8025u32, // or    $s0, $ra, $zero
                0x3c08_8000,    // lui   $t0, 0x8000
                0x3c09_cafe,    // lui   $t1, 0xcafe
                0x3529_babe,    // ori   $t1, $t1, 0xbabe
                0xad09_13f0,    // sw    $t1, 0x13f0($t0) (nonzero leading data!)
                0xad09_13f4,    // sw    $t1, 0x13f4($t0)
                0xad09_13f8,    // sw    $t1, 0x13f8($t0)
                0xad09_13fc,    // sw    $t1, 0x13fc($t0)
            ];
            boot.extend(pi_transfer(OVERLAY_PA, 0x1000_0000 | OVERLAY_ROM, 16, PI_WR_LEN));
            boot.extend(pi_transfer(OUTSIDE_PA, 0x1000_0000 | OUTSIDE_ROM, 16, PI_WR_LEN));
            boot.extend_from_slice(&[
                0x0c00_0500, // jal   0x8000_1400 (in-boot-shadow overlay)
                0x0000_0000, // nop
                0x0c08_0000, // jal   0x8020_0000 (independent outside-boot bank)
                0x0000_0000, // nop
                0x0200_f825, // or    $ra, $s0, $zero
                0x03e0_0008, // jr    $ra
                0x0000_0000, // nop
            ]);
            let mut raw = vec![0u8; 0x5000];
            put_u32(&mut raw, 0x00, 0x8037_1240);
            put_u32(&mut raw, 0x08, BOOT_START);
            for (idx, &w) in boot.iter().enumerate() {
                put_u32(&mut raw, 0x1000 + idx * 4, w);
            }
            put_u32(&mut raw, OVERLAY_ROM as usize, 0x2402_0011);
            put_u32(&mut raw, OVERLAY_ROM as usize + 4, 0x03e0_0008);
            put_u32(&mut raw, OUTSIDE_ROM as usize, 0x2402_0022);
            put_u32(&mut raw, OUTSIDE_ROM as usize + 4, 0x03e0_0008);

            let rom = normalize(&raw).unwrap();
            let receipt = run_deterministic_boot_capture(
                &rom,
                BootCaptureConfigV1::stop_at_first_launch(4_096),
            )
            .expect("contained in-boot-shadow + outside-boot banks must capture");
            assert_eq!(receipt.banks.len(), 2);
            assert_eq!(receipt.banks[0].va_start, OVERLAY_VA);
            assert_eq!(receipt.banks[0].va_end, OVERLAY_VA + 16);
            assert_eq!(receipt.banks[1].va_start, OUTSIDE_VA);
            assert_eq!(receipt.banks[1].va_end, OUTSIDE_VA + 16);

            let mut facts = make_boot_facts(None);
            let admission = admit_boot_capture_receipt_reconciled(&rom, &mut facts, &receipt)
                .expect("contained in-boot-shadow + outside-boot banks must admit");
            assert_eq!(admission.boot_trim_va_end, Some(OVERLAY_VA));
            assert!(admission.requires_guarded_catalog);
            assert_eq!(admission.admitted_banks.len(), 2);

            // 3a. Negative control: proven boot entry in tail MUST fail closed
            //     with ProvenEntryInTail and publish ZERO facts.
            let mut facts_proven_tail = make_boot_facts(Some(OVERLAY_VA + 0x100));
            let facts_before = facts_proven_tail.facts().len();
            let banks_before = facts_proven_tail.proven_bank_images();
            let err = admit_boot_capture_receipt_reconciled(&rom, &mut facts_proven_tail, &receipt)
                .unwrap_err();
            assert!(
                matches!(
                    err,
                    BootCaptureError::GenerationalBootPhysicalAlias {
                        trim_refusal: Some(BootTailTrimRefusal::ProvenEntryInTail { pc }),
                        ..
                    } if pc == OVERLAY_VA + 0x100
                ),
                "expected ProvenEntryInTail, got {err:?}"
            );
            assert_eq!(facts_proven_tail.facts().len(), facts_before);
            assert_eq!(facts_proven_tail.proven_bank_images(), banks_before);
        }

        // 3b. Negative control: executed resident boot word above overlay MUST
        //     fail closed with ExecutedBootWordInTail and publish ZERO facts.
        {
            const OVERLAY_ROM: u32 = 0x4000;
            const HIGH_HELPER_VA: u32 = 0x8000_1800;
            let mut boot = vec![0x03e0_8025u32]; // or $s0, $ra, $zero
            boot.extend(pi_transfer(OVERLAY_PA, 0x1000_0000 | OVERLAY_ROM, 16, PI_WR_LEN));
            boot.extend_from_slice(&[
                0x0c00_0500, // jal 0x8000_1400 (overlay runs first)
                0x0000_0000, // nop
                0x0c00_0600, // jal 0x8000_1800 (resident boot executes ABOVE split!)
                0x0000_0000, // nop
                0x0200_f825, // or  $ra, $s0, $zero
                0x03e0_0008, // jr  $ra
                0x0000_0000, // nop
            ]);
            let mut raw = vec![0u8; 0x5000];
            put_u32(&mut raw, 0x00, 0x8037_1240);
            put_u32(&mut raw, 0x08, BOOT_START);
            for (idx, &w) in boot.iter().enumerate() {
                put_u32(&mut raw, 0x1000 + idx * 4, w);
            }
            put_u32(
                &mut raw,
                0x1000 + (HIGH_HELPER_VA - BOOT_START) as usize,
                0x03e0_0008,
            );
            put_u32(&mut raw, OVERLAY_ROM as usize, 0x2402_0033);
            put_u32(&mut raw, OVERLAY_ROM as usize + 4, 0x03e0_0008);
            let rom = normalize(&raw).unwrap();
            let receipt = run_deterministic_boot_capture(
                &rom,
                BootCaptureConfigV1::stop_at_first_launch(4_096),
            )
            .expect("capture observes overlay before high resident helper");
            let mut facts = make_boot_facts(None);
            let facts_before = facts.facts().len();
            let banks_before = facts.proven_bank_images();
            let err =
                admit_boot_capture_receipt_reconciled(&rom, &mut facts, &receipt).unwrap_err();
            assert!(
                matches!(
                    err,
                    BootCaptureError::GenerationalBootPhysicalAlias {
                        trim_refusal: Some(BootTailTrimRefusal::ExecutedBootWordInTail { pa }),
                        ..
                    } if pa >= (HIGH_HELPER_VA & 0x1fff_ffff)
                ),
                "expected ExecutedBootWordInTail, got {err:?}"
            );
            assert_eq!(facts.facts().len(), facts_before);
            assert_eq!(facts.proven_bank_images(), banks_before);
        }

        // 3c. Negative control: jump table in tail MUST fail closed with
        //     JumpTableMemoryInTail and publish ZERO facts.
        {
            const OVERLAY_ROM: u32 = 0x4000;
            const JT_VA: u32 = 0x8000_1800;
            // Boot has a statically reachable switch reading jump table at JT_VA
            // (0x8000_1800). At boot entry `$a0 == 0`, so `beq $a0, $zero, default`
            // skips the switch at capture time while static value-set analysis
            // keeps `$a0` symbolic and resolves the bounded switch table at JT_VA.
            let mut boot = vec![
                0x03e0_8025u32, // 0x8000_0400: or    $s0, $ra, $zero
                0x1080_000b,    // 0x8000_0404: beq   $a0, $zero, +11 -> 0x8000_0434
                0x0000_0000,    // 0x8000_0408: nop
                0x2c88_0003,    // 0x8000_040c: sltiu $t0, $a0, 3
                0x1100_0008,    // 0x8000_0410: beq   $t0, $zero, +8 -> 0x8000_0434
                0x0000_0000,    // 0x8000_0414: nop
                0x0004_4880,    // 0x8000_0418: sll   $t1, $a0, 2
                0x3c0a_8000,    // 0x8000_041c: lui   $t2, 0x8000
                0x0149_5021,    // 0x8000_0420: addu  $t2, $t2, $t1
                0x8d4b_1800,    // 0x8000_0424: lw    $t3, 0x1800($t2)
                0x0160_0008,    // 0x8000_0428: jr    $t3
                0x0000_0000,    // 0x8000_042c: nop
                0x03e0_0008,    // 0x8000_0430: jr    $ra (switch case)
            ];
            // 0x8000_0434: default arm loads overlay at 0x8000_1400 and calls it.
            boot.extend(pi_transfer(OVERLAY_PA, 0x1000_0000 | OVERLAY_ROM, 16, PI_WR_LEN));
            boot.extend_from_slice(&[
                0x0c00_0500, // jal 0x8000_1400
                0x0000_0000, // nop
                0x0200_f825, // or  $ra, $s0, $zero
                0x03e0_0008, // jr  $ra
                0x0000_0000, // nop
            ]);
            let mut raw = vec![0u8; 0x5000];
            put_u32(&mut raw, 0x00, 0x8037_1240);
            put_u32(&mut raw, 0x08, BOOT_START);
            for (idx, &w) in boot.iter().enumerate() {
                put_u32(&mut raw, 0x1000 + idx * 4, w);
            }
            put_u32(&mut raw, 0x1000 + (JT_VA - BOOT_START) as usize, 0x8000_0430);
            put_u32(
                &mut raw,
                0x1000 + (JT_VA - BOOT_START) as usize + 4,
                0x8000_0430,
            );
            put_u32(
                &mut raw,
                0x1000 + (JT_VA - BOOT_START) as usize + 8,
                0x8000_0434,
            );
            put_u32(&mut raw, OVERLAY_ROM as usize, 0x2402_0044);
            put_u32(&mut raw, OVERLAY_ROM as usize + 4, 0x03e0_0008);
            let rom = normalize(&raw).unwrap();
            let receipt = run_deterministic_boot_capture(
                &rom,
                BootCaptureConfigV1::stop_at_first_launch(4_096),
            )
            .expect("capture observes overlay beside untaken switch");
            let mut facts = make_boot_facts(None);
            let facts_before = facts.facts().len();
            let banks_before = facts.proven_bank_images();
            let err =
                admit_boot_capture_receipt_reconciled(&rom, &mut facts, &receipt).unwrap_err();
            assert!(
                matches!(
                    err,
                    BootCaptureError::GenerationalBootPhysicalAlias {
                        trim_refusal: Some(BootTailTrimRefusal::JumpTableMemoryInTail {
                            memory_va,
                            ..
                        }),
                        ..
                    } if (JT_VA..JT_VA + 12).contains(&memory_va)
                ),
                "expected JumpTableMemoryInTail in [0x{JT_VA:08x}, +12), got {err:?}"
            );
            assert_eq!(facts.facts().len(), facts_before);
            assert_eq!(facts.proven_bank_images(), banks_before);
        }

        // 3d. Negative control: KSEG1 alias over resident `boot` physical memory
        //     under guarded admission MUST fail closed with
        //     GenerationalBootPhysicalAlias and publish ZERO facts.
        {
            const OVERLAY_ROM: u32 = 0x4000;
            let mut boot = vec![0x03e0_8025u32]; // or $s0, $ra, $zero
            boot.extend(pi_transfer(OVERLAY_PA, 0x1000_0000 | OVERLAY_ROM, 16, PI_WR_LEN));
            boot.extend_from_slice(&[
                0x3c08_a000, // lui $t0, 0xa000 (KSEG1 alias of boot physical!)
                0x3508_1400, // ori $t0, $t0, 0x1400
                0x0100_f809, // jalr $t0
                0x0000_0000, // nop
                0x0200_f825, // or  $ra, $s0, $zero
                0x03e0_0008, // jr  $ra
                0x0000_0000, // nop
            ]);
            let mut raw = vec![0u8; 0x5000];
            put_u32(&mut raw, 0x00, 0x8037_1240);
            put_u32(&mut raw, 0x08, BOOT_START);
            for (idx, &w) in boot.iter().enumerate() {
                put_u32(&mut raw, 0x1000 + idx * 4, w);
            }
            put_u32(&mut raw, OVERLAY_ROM as usize, 0x2402_0055);
            put_u32(&mut raw, OVERLAY_ROM as usize + 4, 0x03e0_0008);
            let rom = normalize(&raw).unwrap();
            // Use V2 config so admission requires guarded catalog and hits
            // `ensure_boot_physical_immutability` on the KSEG1 alias.
            let receipt = run_deterministic_boot_capture(
                &rom,
                BootCaptureConfigV1::complete_modeled_tasks(4_096)
                    .with_input_schedule(BootInputScheduleV1::TitleAdvanceV1),
            )
            .expect("KSEG1 alias executes under capture");
            let mut facts = make_boot_facts(None);
            let facts_before = facts.facts().len();
            let banks_before = facts.proven_bank_images();
            let err =
                admit_boot_capture_receipt_reconciled(&rom, &mut facts, &receipt).unwrap_err();
            assert!(
                matches!(
                    err,
                    BootCaptureError::GenerationalBootPhysicalAlias {
                        trim_refusal: None,
                        ..
                    }
                ),
                "KSEG1 alias over boot physical memory must fail closed with GenerationalBootPhysicalAlias, got {err:?}"
            );
            assert_eq!(facts.facts().len(), facts_before);
            assert_eq!(facts.proven_bank_images(), banks_before);
        }

        // 3e. Negative controls (B1): leading trim MUST NOT hide overwritten
        //     resident code — both for a proven resident entry and for an
        //     untaken resident branch target at 0x8000_13f0, across BOTH live
        //     and superseded banks.
        {
            const OVERWRITTEN_RESIDENT_VA: u32 = 0x8000_13f0;
            const OVERLAY_ROM: u32 = 0x4000;

            // (i) Proven resident entry at 0x8000_13f0 overwritten before
            //     overlay entry at 0x8000_1400.
            let mut boot_proven = vec![
                0x03e0_8025u32, // or  $s0, $ra, $zero
                0x3c08_8000,    // lui $t0, 0x8000
                0x3c09_dead,    // lui $t1, 0xdead
                0x3529_beef,    // ori $t1, $t1, 0xbeef
                0xad09_13f0,    // sw  $t1, 0x13f0($t0) (overwrites resident 0x8000_13f0!)
                0xad09_13f4,    // sw  $t1, 0x13f4($t0)
                0xad09_13f8,    // sw  $t1, 0x13f8($t0)
                0xad09_13fc,    // sw  $t1, 0x13fc($t0)
            ];
            boot_proven.extend(pi_transfer(OVERLAY_PA, 0x1000_0000 | OVERLAY_ROM, 16, PI_WR_LEN));
            boot_proven.extend_from_slice(&[
                0x0c00_0500, // jal 0x8000_1400
                0x0000_0000, // nop
                0x0200_f825, // or  $ra, $s0, $zero
                0x03e0_0008, // jr  $ra
                0x0000_0000, // nop
            ]);
            let mut raw_proven = vec![0u8; 0x5000];
            put_u32(&mut raw_proven, 0x00, 0x8037_1240);
            put_u32(&mut raw_proven, 0x08, BOOT_START);
            for (idx, &w) in boot_proven.iter().enumerate() {
                put_u32(&mut raw_proven, 0x1000 + idx * 4, w);
            }
            put_u32(
                &mut raw_proven,
                0x1000 + (OVERWRITTEN_RESIDENT_VA - BOOT_START) as usize,
                0x03e0_0008, // resident `jr $ra` at 0x8000_13f0
            );
            put_u32(&mut raw_proven, OVERLAY_ROM as usize, 0x2402_0077);
            put_u32(&mut raw_proven, OVERLAY_ROM as usize + 4, 0x03e0_0008);
            let rom_proven = normalize(&raw_proven).unwrap();
            let receipt_proven = run_deterministic_boot_capture(
                &rom_proven,
                BootCaptureConfigV1::stop_at_first_launch(4_096),
            )
            .expect("capture trims [0x8000_13f0, 0x8000_1400) before admission");
            assert_eq!(receipt_proven.banks[0].va_start, OVERLAY_VA);

            let mut facts_proven = make_boot_facts(Some(OVERWRITTEN_RESIDENT_VA));
            let facts_before = facts_proven.facts().len();
            let banks_before = facts_proven.proven_bank_images();
            let err_proven =
                admit_boot_capture_receipt_reconciled(&rom_proven, &mut facts_proven, &receipt_proven)
                    .unwrap_err();
            assert!(
                matches!(
                    err_proven,
                    BootCaptureError::GenerationalBootPhysicalAlias {
                        trim_refusal: Some(BootTailTrimRefusal::OverwrittenResidentPrefixWord {
                            va: OVERWRITTEN_RESIDENT_VA
                        }),
                        ..
                    }
                ),
                "trimmed overwrite of proven resident entry must fail closed, got {err_proven:?}"
            );
            assert_eq!(facts_proven.facts().len(), facts_before);
            assert_eq!(facts_proven.proven_bank_images(), banks_before);

            // (ii) Untaken resident branch target at 0x8000_13f0 overwritten
            //      before overlay at 0x8000_1400.
            //      At 0x8000_0404: `bne $a0, $zero, +0x3fa` -> target = 0x8000_0408 + 0x0fe8 = 0x8000_13f0
            //      ($a0 == 0 at boot so branch is untaken at capture time).
            let mut boot_branch = vec![
                0x03e0_8025u32, // 0x8000_0400: or  $s0, $ra, $zero
                0x1480_03fa,    // 0x8000_0404: bne $a0, $zero, 0x8000_13f0 (untaken!)
                0x0000_0000,    // 0x8000_0408: nop
                0x3c08_8000,    // lui $t0, 0x8000
                0x3c09_dead,    // lui $t1, 0xdead
                0x3529_beef,    // ori $t1, $t1, 0xbeef
                0xad09_13f0,    // sw  $t1, 0x13f0($t0) (overwrites untaken branch target!)
                0xad09_13f4,    // sw  $t1, 0x13f4($t0)
                0xad09_13f8,    // sw  $t1, 0x13f8($t0)
                0xad09_13fc,    // sw  $t1, 0x13fc($t0)
            ];
            boot_branch.extend(pi_transfer(OVERLAY_PA, 0x1000_0000 | OVERLAY_ROM, 16, PI_WR_LEN));
            boot_branch.extend_from_slice(&[
                0x0c00_0500, // jal 0x8000_1400
                0x0000_0000, // nop
                0x0200_f825, // or  $ra, $s0, $zero
                0x03e0_0008, // jr  $ra
                0x0000_0000, // nop
            ]);
            let mut raw_branch = vec![0u8; 0x5000];
            put_u32(&mut raw_branch, 0x00, 0x8037_1240);
            put_u32(&mut raw_branch, 0x08, BOOT_START);
            for (idx, &w) in boot_branch.iter().enumerate() {
                put_u32(&mut raw_branch, 0x1000 + idx * 4, w);
            }
            put_u32(
                &mut raw_branch,
                0x1000 + (OVERWRITTEN_RESIDENT_VA - BOOT_START) as usize,
                0x03e0_0008, // resident `jr $ra` at 0x8000_13f0
            );
            put_u32(&mut raw_branch, OVERLAY_ROM as usize, 0x2402_0077);
            put_u32(&mut raw_branch, OVERLAY_ROM as usize + 4, 0x03e0_0008);
            let rom_branch = normalize(&raw_branch).unwrap();
            let receipt_branch = run_deterministic_boot_capture(
                &rom_branch,
                BootCaptureConfigV1::stop_at_first_launch(4_096),
            )
            .expect("capture trims overwritten untaken branch prefix");
            assert_eq!(receipt_branch.banks[0].va_start, OVERLAY_VA);

            let mut facts_branch = make_boot_facts(None);
            let facts_before = facts_branch.facts().len();
            let banks_before = facts_branch.proven_bank_images();
            let err_branch =
                admit_boot_capture_receipt_reconciled(&rom_branch, &mut facts_branch, &receipt_branch)
                    .unwrap_err();
            assert!(
                matches!(
                    err_branch,
                    BootCaptureError::GenerationalBootPhysicalAlias {
                        trim_refusal: Some(BootTailTrimRefusal::OverwrittenResidentPrefixWord {
                            va: OVERWRITTEN_RESIDENT_VA
                        }),
                        ..
                    }
                ),
                "trimmed overwrite of untaken resident branch target must fail closed, got {err_branch:?}"
            );
            assert_eq!(facts_branch.facts().len(), facts_before);
            assert_eq!(facts_branch.proven_bank_images(), banks_before);

            // (iii) Superseded-bank variant: overwrite 0x8000_13f0 before gen-0
            //       runs, then restore 0x8000_13f0 to cold bytes (`jr $ra; nop`)
            //       and replace 0x8000_1400 with gen-1 so ONLY the superseded
            //       gen-0 trim saw the overwrite. Admission MUST still fail
            //       closed with OverwrittenResidentPrefixWord and zero facts.
            let mut boot_sup_ov = boot_branch[..boot_branch.len() - 3].to_vec();
            boot_sup_ov.extend_from_slice(&[
                0x3c08_8000, // lui $t0, 0x8000
                0x3c09_03e0, // lui $t1, 0x03e0
                0x3529_0008, // ori $t1, $t1, 0x0008 (`jr $ra`)
                0xad09_13f0, // sw  $t1, 0x13f0($t0) (restores cold word before gen-1!)
                0xad00_13f4, // sw  $zero, 0x13f4($t0)
                0xad00_13f8, // sw  $zero, 0x13f8($t0)
                0xad00_13fc, // sw  $zero, 0x13fc($t0)
                0x3c09_2402, // lui $t1, 0x2402
                0x3529_0088, // ori $t1, $t1, 0x0088 (`addiu $v0, $zero, 0x88`)
                0xad09_1400, // sw  $t1, 0x1400($t0) (supersedes gen-0!)
                0x0c00_0500, // jal 0x8000_1400 (runs gen-1!)
                0x0000_0000, // nop
                0x0200_f825, // or  $ra, $s0, $zero
                0x03e0_0008, // jr  $ra
                0x0000_0000, // nop
            ]);
            let mut raw_sup_ov = vec![0u8; 0x5000];
            put_u32(&mut raw_sup_ov, 0x00, 0x8037_1240);
            put_u32(&mut raw_sup_ov, 0x08, BOOT_START);
            for (idx, &w) in boot_sup_ov.iter().enumerate() {
                put_u32(&mut raw_sup_ov, 0x1000 + idx * 4, w);
            }
            put_u32(
                &mut raw_sup_ov,
                0x1000 + (OVERWRITTEN_RESIDENT_VA - BOOT_START) as usize,
                0x03e0_0008,
            );
            put_u32(&mut raw_sup_ov, OVERLAY_ROM as usize, 0x2402_0077);
            put_u32(&mut raw_sup_ov, OVERLAY_ROM as usize + 4, 0x03e0_0008);
            let rom_sup_ov = normalize(&raw_sup_ov).unwrap();
            let receipt_sup_ov = run_deterministic_boot_capture(
                &rom_sup_ov,
                BootCaptureConfigV1::stop_at_first_launch(4_096),
            )
            .expect("superseded variant captures both generations");
            assert_eq!(receipt_sup_ov.superseded_banks, 1);

            let mut facts_sup_ov = make_boot_facts(None);
            let facts_before = facts_sup_ov.facts().len();
            let banks_before = facts_sup_ov.proven_bank_images();
            let err_sup_ov = admit_boot_capture_receipt_reconciled(
                &rom_sup_ov,
                &mut facts_sup_ov,
                &receipt_sup_ov,
            )
            .unwrap_err();
            assert!(
                matches!(
                    err_sup_ov,
                    BootCaptureError::GenerationalBootPhysicalAlias {
                        trim_refusal: Some(BootTailTrimRefusal::OverwrittenResidentPrefixWord {
                            va: OVERWRITTEN_RESIDENT_VA
                        }),
                        ..
                    }
                ),
                "superseded trimmed overwrite of resident branch target must fail closed, got {err_sup_ov:?}"
            );
            assert_eq!(facts_sup_ov.facts().len(), facts_before);
            assert_eq!(facts_sup_ov.proven_bank_images(), banks_before);

            // (iv) Superseded zero-prefix restored AFTER supersession: zero
            //      resident branch target `0x8000_13f0..0x8000_13fc` before gen-0
            //      runs at `0x8000_1400`, supersede `0x8000_1400` with gen-1,
            //      and THEN restore `0x8000_13f0` back to cold bytes (`jr $ra`).
            //      The probe's leading-zero trim advances gen-0's physical start
            //      past `0x8000_13f0`, and gen-1 sees restored cold bytes;
            //      `GenerationLedger` MUST preserve the discarded-prefix
            //      overwrite evidence and fail closed with zero facts published.
            let mut boot_sup_zero = vec![
                0x03e0_8025, // or  $s0, $ra, $zero
                0x1480_03fa, // 0x8000_0404: bne $a0, $zero, 0x8000_13f0 (untaken!)
                0x0000_0000, // nop
            ];
            boot_sup_zero.extend(pi_transfer(
                0x0000_1400,
                0x1000_0000 | OVERLAY_ROM,
                0x40,
                PI_WR_LEN,
            ));
            boot_sup_zero.extend_from_slice(&[
                0x3c08_8000, // lui $t0, 0x8000
                0xad00_13f0, // sw  $zero, 0x13f0($t0) (zeroes resident branch target!)
                0xad00_13f4, // sw  $zero, 0x13f4($t0)
                0xad00_13f8, // sw  $zero, 0x13f8($t0)
                0xad00_13fc, // sw  $zero, 0x13fc($t0)
                0x0c00_0500, // jal 0x8000_1400 (runs gen-0 while 0x8000_13f0 == 0!)
                0x0000_0000, // nop
                // Supersede gen-0 first (while 0x8000_13f0 is still zeroed),
                // then restore 0x8000_13f0 back to cold bytes AFTER supersession.
                0x3c08_8000, // lui $t0, 0x8000
                0x3c09_2402, // lui $t1, 0x2402
                0x3529_0088, // ori $t1, $t1, 0x0088 (`addiu $v0, $zero, 0x88`)
                0xad09_1400, // sw  $t1, 0x1400($t0) (supersedes gen-0!)
                0x0c00_0500, // jal 0x8000_1400 (runs gen-1!)
                0x0000_0000, // nop
                0x3c08_8000, // lui $t0, 0x8000
                0x3c09_03e0, // lui $t1, 0x03e0
                0x3529_0008, // ori $t1, $t1, 0x0008 (`jr $ra`)
                0xad09_13f0, // sw  $t1, 0x13f0($t0) (restores cold word AFTER supersession!)
                0x0200_f825, // or  $ra, $s0, $zero
                0x03e0_0008, // jr  $ra
                0x0000_0000, // nop
            ]);
            let mut raw_sup_zero = vec![0u8; 0x5000];
            put_u32(&mut raw_sup_zero, 0x00, 0x8037_1240);
            put_u32(&mut raw_sup_zero, 0x08, BOOT_START);
            for (idx, &w) in boot_sup_zero.iter().enumerate() {
                put_u32(&mut raw_sup_zero, 0x1000 + idx * 4, w);
            }
            put_u32(
                &mut raw_sup_zero,
                0x1000 + (OVERWRITTEN_RESIDENT_VA - BOOT_START) as usize,
                0x03e0_0008,
            );
            put_u32(&mut raw_sup_zero, OVERLAY_ROM as usize, 0x2402_0077);
            put_u32(&mut raw_sup_zero, OVERLAY_ROM as usize + 4, 0x03e0_0008);
            let rom_sup_zero = normalize(&raw_sup_zero).unwrap();
            let receipt_sup_zero = run_deterministic_boot_capture(
                &rom_sup_zero,
                BootCaptureConfigV1::stop_at_first_launch(4_096),
            )
            .expect("superseded zero-prefix variant captures both generations");
            assert_eq!(receipt_sup_zero.superseded_banks, 1);

            let mut facts_sup_zero = make_boot_facts(None);
            let facts_before = facts_sup_zero.facts().len();
            let banks_before = facts_sup_zero.proven_bank_images();
            let err_sup_zero = admit_boot_capture_receipt_reconciled(
                &rom_sup_zero,
                &mut facts_sup_zero,
                &receipt_sup_zero,
            )
            .unwrap_err();
            assert!(
                matches!(
                    err_sup_zero,
                    BootCaptureError::GenerationalBootPhysicalAlias {
                        trim_refusal: Some(BootTailTrimRefusal::OverwrittenResidentPrefixWord {
                            va: OVERWRITTEN_RESIDENT_VA
                        }),
                        ..
                    }
                ),
                "superseded zeroed-then-restored resident word must fail closed, got {err_sup_zero:?}"
            );
            assert_eq!(facts_sup_zero.facts().len(), facts_before);
            assert_eq!(facts_sup_zero.proven_bank_images(), banks_before);
        }
    }

    const ERET: u32 = 0x4200_0018;
    const MI_MASK_SET_AI: u32 = 0x0020;
    const MI_MASK_SET_VI: u32 = 0x0080;
    const REALISTIC: BootCaptureViCadenceV2 = BootCaptureViCadenceV2::Realistic250k;

    /// Boot words that store `handler` at the general exception vector.
    fn install_exception_handler(handler: &[u32]) -> Vec<u32> {
        let mut words = vec![0x3c08_8000]; // lui $t0, 0x8000
        for (i, &word) in handler.iter().enumerate() {
            words.extend([
                0x3c09_0000 | (word >> 16),      // lui $t1, hi
                0x3529_0000 | (word & 0xffff),   // ori $t1, $t1, lo
                0xad09_0180 + (i as u32) * 4,    // sw  $t1, 0x180 + 4i($t0)
            ]);
        }
        words
    }

    /// Boot words that unmask one RCP interrupt and set `Status.IE | IM2`.
    fn enable_rcp_interrupt(mi_mask_set: u32) -> Vec<u32> {
        vec![
            0x3c08_a430,               // lui  $t0, 0xa430
            0x3409_0000 | mi_mask_set, // ori  $t1, $zero, set bit
            0xad09_000c,               // sw   $t1, 0x0c($t0) (MI_INTR_MASK)
            0x3c08_3400,               // lui  $t0, 0x3400
            0x3508_0401,               // ori  $t0, $t0, 0x0401
            0x4088_6000,               // mtc0 $t0, Status
        ]
    }

    /// Handler tail: burn `2 * (iterations + 1)` instructions in `$k1`, return.
    fn handler_work_then_eret(iterations: u32) -> [u32; 4] {
        assert!(iterations <= 0xffff);
        [
            0x341b_0000 | iterations, // ori   $k1, $zero, iterations
            0x1760_ffff,              // bne   $k1, $zero, -1
            0x277b_ffff,              // addiu $k1, $k1, -1
            ERET,
        ]
    }

    /// Boot tail: load the 12-byte payload into the slot, call it, return.
    fn load_slot_payload_and_return() -> Vec<u32> {
        let mut words = vec![0x03e0_b825]; // or $s7, $ra, $zero
        words.extend(pi_transfer(0x0020_0000, 0x1000_2000, 12, PI_WR_LEN));
        words.extend([
            0x0c08_0000, // jal 0x8020_0000
            0x0000_0000,
            0x02e0_f825, // or  $ra, $s7, $zero
            0x03e0_0008, // jr  $ra
            0x0000_0000,
        ]);
        words
    }

    const SLOT_PAYLOAD: [u32; 3] = [returns(42), 0x03e0_0008, 0x0000_0000];

    /// A software mixer: every `MI_INTR_AI` queues the next 400-sample buffer
    /// and mixes for 50,000 instructions, while the main thread needs 400,000
    /// instructions of its own before it loads and calls a second bank.
    fn ai_software_mixer_rom() -> NormalizedRom {
        let mut mixer = vec![
            0x3c1a_a450, // lui $k0, 0xa450
            0xaf40_000c, // sw  $zero, 0x0c($k0) (ack MI_INTR_AI)
            0x341b_0640, // ori $k1, $zero, 0x640
            0xaf5b_0004, // sw  $k1, 4($k0) (AI_LEN: queue the next buffer)
        ];
        mixer.extend(handler_work_then_eret(25_000));

        let mut boot = install_exception_handler(&mixer);
        boot.extend([
            0x3c10_a450, // lui   $s0, 0xa450
            0x2408_05f0, // addiu $t0, $zero, 1520
            0xae08_0010, // sw    $t0, 0x10($s0) (AI_DACRATE)
            0x2408_0001, // addiu $t0, $zero, 1
            0xae08_0008, // sw    $t0, 0x08($s0) (AI_CONTROL)
        ]);
        boot.extend(enable_rcp_interrupt(MI_MASK_SET_AI));
        boot.extend([
            0x3c08_0010, // lui   $t0, 0x0010
            0xae08_0000, // sw    $t0, 0x00($s0) (AI_DRAM_ADDR)
            0x2408_0640, // addiu $t0, $zero, 0x640
            0xae08_0004, // sw    $t0, 0x04($s0) (AI_LEN)
            0x3c0b_0003, // lui   $t3, 3
            0x356b_0d40, // ori   $t3, $t3, 0x0d40 (200,000)
            0x1560_ffff, // bne   $t3, $zero, -1
            0x256b_ffff, // addiu $t3, $t3, -1
        ]);
        boot.extend(load_slot_payload_and_return());
        rom_with_boot_and_payload(&boot, &SLOT_PAYLOAD)
    }

    /// The main thread busy-waits for three VI ticks counted by a handler that
    /// works for `2 * (handler_iterations + 1)` instructions each tick, then
    /// loads and calls a second bank.
    fn vi_tick_wait_rom(handler_iterations: u32) -> NormalizedRom {
        let mut handler = vec![
            0x3c1a_a440, // lui   $k0, 0xa440
            0xaf40_0010, // sw    $zero, 0x10($k0) (VI_CURRENT: ack MI_INTR_VI)
            0x3c1a_8030, // lui   $k0, 0x8030
            0x8f5b_0000, // lw    $k1, 0($k0)
            0x277b_0001, // addiu $k1, $k1, 1
            0xaf5b_0000, // sw    $k1, 0($k0)
        ];
        handler.extend(handler_work_then_eret(handler_iterations));

        let mut boot = install_exception_handler(&handler);
        boot.extend([
            0x3c0c_8030, // lui   $t4, 0x8030
            0xad80_0000, // sw    $zero, 0($t4) (tick counter)
        ]);
        boot.extend(enable_rcp_interrupt(MI_MASK_SET_VI));
        boot.extend([
            0x8d89_0000, // lw    $t1, 0($t4)
            0x2d2a_0003, // sltiu $t2, $t1, 3
            0x1540_fffd, // bne   $t2, $zero, -3
            0x0000_0000,
        ]);
        boot.extend(load_slot_payload_and_return());
        rom_with_boot_and_payload(&boot, &SLOT_PAYLOAD)
    }

    fn assert_realistic_neutral_slot_receipt(
        rom: &NormalizedRom,
        config: BootCaptureConfigV1,
        receipt: &BootCaptureReceiptV1,
    ) {
        assert_eq!(receipt.schema, BOOT_CAPTURE_RECEIPT_SCHEMA_V2);
        assert_eq!(receipt.input_schedule, BootInputScheduleV1::Neutral);
        assert_eq!(receipt.vi_cadence, REALISTIC);
        assert_eq!(receipt.config(), config);
        assert_eq!(receipt.deterministic_runs, 2);
        assert!(receipt.requires_guarded_catalog_admission());
        assert_eq!(
            receipt
                .banks
                .iter()
                .map(|bank| (bank.bank.as_str(), bank.va_start, bank.va_end))
                .collect::<Vec<_>>(),
            [("boot_capture_80200000", SLOT, SLOT + 12)]
        );
        validate_boot_capture_receipt(receipt, rom).unwrap();

        let wire = serde_json::to_value(receipt).unwrap();
        assert_eq!(wire["schema"], BOOT_CAPTURE_RECEIPT_SCHEMA_V2);
        assert_eq!(wire["vi_cadence"], "realistic250k");
        assert!(wire.get("input_schedule").is_none());
        assert_eq!(
            serde_json::from_value::<BootCaptureReceiptV1>(wire).unwrap(),
            *receipt
        );

        let mut facts = FactDb::new();
        seed_synthetic_boot_bank_facts(&mut facts);
        let admitted = admit_boot_capture_receipt(rom, &mut facts, receipt).unwrap();
        assert_eq!(admitted.len(), 1);
        assert_eq!(
            admitted[0].evaluator,
            MaterializationEvaluatorV1::DeterministicBootCaptureV2 {
                instruction_budget: config.instruction_budget,
                rsp_launch_policy: config.rsp_launch_policy,
                input_schedule: BootInputScheduleV1::Neutral,
                vi_cadence: REALISTIC,
                physical_start: 0x0020_0000,
                byte_len: 12,
                generation: 0,
            }
        );
        let limits = MaterializedImageLimitsV1::default();
        let rederived = evaluate_materialized_image_with_cache_v1(
            rom,
            &facts,
            &admitted[0].source,
            &admitted[0].evaluator,
            limits,
            None,
        )
        .unwrap();
        assert_eq!(rederived.bytes(), receipt.banks[0].bytes.as_slice());
        // A V2 evaluator naming neither a schedule nor a cadence is not one
        // admission can have produced.
        let stripped = MaterializationEvaluatorV1::DeterministicBootCaptureV2 {
            instruction_budget: config.instruction_budget,
            rsp_launch_policy: config.rsp_launch_policy,
            input_schedule: BootInputScheduleV1::Neutral,
            vi_cadence: BootCaptureViCadenceV2::Legacy33600,
            physical_start: 0x0020_0000,
            byte_len: 12,
            generation: 0,
        };
        assert!(
            evaluate_materialized_image_with_cache_v1(
                rom,
                &facts,
                &admitted[0].source,
                &stripped,
                limits,
                None,
            )
            .is_err()
        );
    }

    #[test]
    fn ai_starved_software_mixer_captures_only_at_realistic_cadence() {
        let rom = ai_software_mixer_rom();
        let legacy = BootCaptureConfigV1::complete_modeled_tasks(1_200_000);
        // At 2,016,000 instructions/s a 400-sample buffer lasts 25,195
        // instructions: it has already drained when the 50,000-instruction
        // mixer returns, so the main thread never retires another instruction.
        assert_eq!(
            run_deterministic_boot_capture(&rom, legacy),
            Err(BootCaptureError::NoCapturedBanks)
        );

        // At 15,000,000 instructions/s the buffer lasts 187,464.
        let realistic = legacy.with_vi_cadence(REALISTIC);
        assert!(realistic.requires_v2_receipt());
        let receipt = run_deterministic_boot_capture(&rom, realistic).unwrap();
        assert_eq!(receipt, run_deterministic_boot_capture(&rom, realistic).unwrap());
        assert!(receipt.retired_instructions < 1_200_000);
        assert_realistic_neutral_slot_receipt(&rom, realistic, &receipt);
        assert_eq!(
            rederive_boot_capture_physical_span_v1(&rom, realistic, 0x0020_0000, 12, 0).unwrap(),
            receipt.banks[0].bytes
        );
        assert!(rederive_boot_capture_physical_span_v1(&rom, legacy, 0x0020_0000, 12, 0).is_err());
    }

    #[test]
    fn vi_starved_busy_wait_finishes_only_at_realistic_cadence() {
        // A 40,000-instruction tick handler outlasts a 33,600-instruction
        // field, so legacy cadence re-enters it forever.
        let rom = vi_tick_wait_rom(20_000);
        let legacy = BootCaptureConfigV1::complete_modeled_tasks(1_500_000);
        assert_eq!(
            run_deterministic_boot_capture(&rom, legacy),
            Err(BootCaptureError::NoCapturedBanks)
        );

        let realistic = legacy.with_vi_cadence(REALISTIC);
        let receipt = run_deterministic_boot_capture(&rom, realistic).unwrap();
        let per_field = REALISTIC.instructions_per_vi_field();
        assert!((3 * per_field..4 * per_field).contains(&receipt.retired_instructions));
        assert_realistic_neutral_slot_receipt(&rom, realistic, &receipt);
    }

    #[test]
    fn cadence_tampering_fails_schema_validation_or_rederivation() {
        // A light tick handler captures at either cadence, three fields in.
        let rom = vi_tick_wait_rom(16);
        let budget = 1_500_000;
        let admit_err = |receipt: &BootCaptureReceiptV1| {
            let mut facts = FactDb::new();
            seed_synthetic_boot_bank_facts(&mut facts);
            let seeded = facts.proven_bank_images().len();
            let err = admit_boot_capture_receipt(&rom, &mut facts, receipt).unwrap_err();
            assert_eq!(facts.proven_bank_images().len(), seeded);
            err
        };

        // A V1 receipt may not carry a non-legacy cadence.
        let v1 = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::complete_modeled_tasks(budget),
        )
        .unwrap();
        assert_eq!(v1.schema, BOOT_CAPTURE_RECEIPT_SCHEMA_V1);
        assert!(!v1.requires_guarded_catalog_admission());
        let legacy_per_field = BootCaptureViCadenceV2::Legacy33600.instructions_per_vi_field();
        assert!((3 * legacy_per_field..4 * legacy_per_field).contains(&v1.retired_instructions));
        let mut v1_claiming_realistic = v1.clone();
        v1_claiming_realistic.vi_cadence = REALISTIC;
        let mut v1_wire = serde_json::to_value(&v1).unwrap();
        v1_wire["vi_cadence"] = "realistic250k".into();
        assert_eq!(
            serde_json::from_value::<BootCaptureReceiptV1>(v1_wire.clone()).unwrap(),
            v1_claiming_realistic
        );
        for forged in [&v1_claiming_realistic] {
            assert!(matches!(
                validate_boot_capture_receipt(forged, &rom),
                Err(BootCaptureError::InconsistentInputScheduleSchema {
                    vi_cadence: REALISTIC,
                    ..
                })
            ));
            assert!(matches!(
                admit_err(forged),
                BootCaptureError::InconsistentInputScheduleSchema { .. }
            ));
        }
        v1_wire["vi_cadence"] = "realistic_250k".into();
        assert!(serde_json::from_value::<BootCaptureReceiptV1>(v1_wire).is_err());

        // A realistic neutral receipt needs both its V2 schema and its cadence.
        let realistic = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::complete_modeled_tasks(budget).with_vi_cadence(REALISTIC),
        )
        .unwrap();
        assert_eq!(realistic.schema, BOOT_CAPTURE_RECEIPT_SCHEMA_V2);
        assert_ne!(realistic.retired_instructions, v1.retired_instructions);
        assert_eq!(realistic.banks, v1.banks);
        let mut downgraded = realistic.clone();
        downgraded.schema = BOOT_CAPTURE_RECEIPT_SCHEMA_V1.to_owned();
        let mut stripped_wire = serde_json::to_value(&realistic).unwrap();
        stripped_wire.as_object_mut().unwrap().remove("vi_cadence");
        let stripped: BootCaptureReceiptV1 = serde_json::from_value(stripped_wire).unwrap();
        for forged in [&downgraded, &stripped] {
            assert!(matches!(
                admit_err(forged),
                BootCaptureError::InconsistentInputScheduleSchema { .. }
            ));
        }
        // Relabelled as the V1 capture it is not, it is replayed and refused.
        let mut relabelled = downgraded.clone();
        relabelled.vi_cadence = BootCaptureViCadenceV2::Legacy33600;
        assert!(matches!(
            admit_err(&relabelled),
            BootCaptureError::RederivationMismatch { .. }
        ));

        // A scripted V2 receipt stays schema-valid under either cadence, so
        // only the replay can catch the wrong one.
        for (captured, claimed) in [
            (REALISTIC, BootCaptureViCadenceV2::Legacy33600),
            (BootCaptureViCadenceV2::Legacy33600, REALISTIC),
        ] {
            let scripted = run_deterministic_boot_capture(
                &rom,
                BootCaptureConfigV1::complete_modeled_tasks(budget)
                    .with_input_schedule(BootInputScheduleV1::TitleAdvanceV1)
                    .with_vi_cadence(captured),
            )
            .unwrap();
            assert_eq!(scripted.schema, BOOT_CAPTURE_RECEIPT_SCHEMA_V2);
            let mut wrong_cadence = scripted.clone();
            wrong_cadence.vi_cadence = claimed;
            validate_boot_capture_receipt(&wrong_cadence, &rom).unwrap();
            assert!(matches!(
                admit_err(&wrong_cadence),
                BootCaptureError::RederivationMismatch { .. }
            ));
            assert_eq!(admit(&rom, &scripted), Ok(1));
        }
    }

    #[test]
    fn legacy_vi_current_keeps_the_64_instruction_half_line_sweep() {
        let legacy = BootCaptureViCadenceV2::Legacy33600;
        assert!(legacy.is_legacy() && !REALISTIC.is_legacy());
        assert_eq!(legacy, BootCaptureViCadenceV2::default());
        for cadence in [legacy, REALISTIC] {
            assert_eq!(
                u64::from(cadence.instructions_per_vi_field()) * 60,
                cadence.insts_per_sec()
            );
        }
        for retired in (0..3 * 33_600).chain([u32::MAX - 1, u32::MAX]) {
            assert_eq!(legacy.vi_current_line(retired), ((retired / 64) % 525) & !1);
        }
        let mut previous = 0;
        for retired in 0..250_000 {
            let line = REALISTIC.vi_current_line(retired);
            assert!(line >= previous && line <= 524 && line.is_multiple_of(2));
            previous = line;
        }
        assert_eq!(previous, 524);
        assert_eq!(REALISTIC.vi_current_line(250_000), 0);
    }

    /// Slot images of 0x30 bytes at ROM `0x2000` and `0x2100`, each with
    /// entries at `0x00`, `0x10` and `0x20` returning values only it holds.
    fn three_entry_slot_rom(steps: &[Vec<u32>]) -> NormalizedRom {
        let mut boot = vec![0x03e0_8025]; // or $s0, $ra, $zero
        boot.extend(steps.concat());
        boot.extend_from_slice(&[0x0200_f825, 0x03e0_0008, 0x0000_0000]);
        let mut payloads = vec![0; 0x80];
        for image in 0..2 {
            for entry in 0..3 {
                payloads[image * 0x40 + entry * 4..][..3].copy_from_slice(&[
                    returns((image * 3 + entry + 1) as u32),
                    0x03e0_0008,
                    0,
                ]);
            }
        }
        rom_with_boot_and_payload(&boot, &payloads)
    }

    fn load_three_entry_image(image: u32) -> Vec<u32> {
        pi_transfer(0x0020_0000, 0x1000_2000 + image * 0x100, 0x30, PI_WR_LEN)
    }

    fn slot_roots(steps: &[Vec<u32>]) -> Vec<(String, u8, Vec<u32>)> {
        let rom = three_entry_slot_rom(steps);
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(4_096),
        )
        .unwrap();
        validate_boot_capture_receipt(&receipt, &rom).unwrap();
        assert_eq!(admit(&rom, &receipt), Ok(receipt.banks.len()));
        receipt
            .banks
            .iter()
            .map(|bank| {
                assert_eq!((bank.va_start, bank.va_end), (SLOT, SLOT + 0x30));
                let roots = bank.seed_roots.iter().map(|root| root - SLOT).collect();
                (bank.bank.clone(), bank.bytes[3], roots)
            })
            .collect()
    }

    #[test]
    fn step2_does_not_root_a_later_generation_at_an_entry_only_its_predecessor_ran() {
        let first = "boot_capture_80200000".to_owned();
        let second = "boot_capture_80200000_g1".to_owned();

        // Boot's `jal SLOT + 0x10` ran only while the first image was loaded.
        // The second image holds other code there that nothing entered.
        assert_eq!(
            slot_roots(&[
                load_three_entry_image(0),
                call(0x10),
                load_three_entry_image(1),
                call(0x20),
            ]),
            [
                (first.clone(), 1, vec![0x10]),
                (second.clone(), 4, vec![0x20]),
            ]
        );

        // An entry the later generation did run stays its root.
        assert_eq!(
            slot_roots(&[
                load_three_entry_image(0),
                call(0x10),
                load_three_entry_image(1),
                call(0x10),
                call(0x20),
            ]),
            [
                (first.clone(), 1, vec![0x10]),
                (second.clone(), 4, vec![0x10, 0x20]),
            ]
        );

        // Reloading the first image makes it live again: the entry an earlier
        // load of that same image ran is still its root, and the entry only
        // the other image ran is not.
        assert_eq!(
            slot_roots(&[
                load_three_entry_image(0),
                call(0x10),
                load_three_entry_image(1),
                call(0x20),
                load_three_entry_image(0),
                call(0x00),
            ]),
            [
                (first.clone(), 1, vec![0x00, 0x10]),
                (second.clone(), 4, vec![0x20]),
            ]
        );

        // A static target no generation ran is still promoted into the live
        // image when it decodes as code.
        assert_eq!(
            slot_roots(&[
                load_three_entry_image(0),
                call(0x00),
                vec![
                    0x2409_0000, // addiu $t1, $zero, 0
                    0x1120_0003, // beq   $t1, $zero, +3
                    0x0000_0000,
                    0x0c08_0004, // jal   SLOT + 0x10
                    0x0000_0000,
                ],
            ]),
            [(first, 1, vec![0x00, 0x10])]
        );
    }

    #[test]
    fn step2_does_not_root_an_existing_bank_at_a_zero_word() {
        // A 0x100-byte load whose code is 12 bytes; boot holds an untaken
        // `jal` into the zero words behind it.
        let capture = |payload: &[u32]| {
            let mut boot = vec![0x03e0_8025]; // or $s0, $ra, $zero
            boot.extend(pi_transfer(0x0020_0000, 0x1000_2000, 0x100, PI_WR_LEN));
            boot.extend(call(0));
            boot.extend([
                0x2409_0000, // addiu $t1, $zero, 0
                0x1120_0003, // beq   $t1, $zero, +3
                0x0000_0000,
                0x0c08_0020, // jal   SLOT + 0x80
                0x0000_0000,
                0x0200_f825, // or    $ra, $s0, $zero
                0x03e0_0008, // jr    $ra
                0x0000_0000,
            ]);
            let rom = rom_with_boot_and_payload(&boot, payload);
            let receipt = run_deterministic_boot_capture(
                &rom,
                BootCaptureConfigV1::stop_at_first_launch(4_096),
            )
            .unwrap();
            assert_eq!(admit(&rom, &receipt), Ok(1));
            let bank = &receipt.banks[0];
            assert_eq!((bank.va_start, bank.va_end), (SLOT, SLOT + 0x100));
            bank.seed_roots.clone()
        };

        let mut payload = vec![0u32; 0x40];
        payload[..3].copy_from_slice(&[returns(1), 0x03e0_0008, 0]);
        assert_eq!(capture(&payload), [SLOT]);

        payload[0x20..0x23].copy_from_slice(&[returns(2), 0x03e0_0008, 0]);
        assert_eq!(capture(&payload), [SLOT, SLOT + 0x80]);
    }

    #[test]
    fn contrast_writes_isolate_canonical_guest_written_while_tainting_observation() {
        // Synthetic ROM that reads unestablished cold SP DMEM (`0xa400_0000`),
        // loads and calls a deterministic payload at `SLOT`, and ONLY when the
        // cold SP word is nonzero (contrast fill) writes a resident-boot guard
        // word at `0x8000_0600` (phys `0x600`).
        //
        // Canonical run must NOT record phys `0x600` in `canonical.guest_written`
        // (contrast isolation), while `admission.observation` MUST record phys
        // `0x600` written (conservative union across contrast runs).
        let guard_pa = 0x600u32;
        let mut boot = vec![0x03e0_8025]; // or $s0, $ra, $zero
        boot.extend(pi_transfer(0x0020_0000, 0x1000_2000, 0x40, PI_WR_LEN));
        boot.extend(call(0));
        boot.extend([
            0x3c08_a400, // lui $t0, 0xa400 (cold SP DMEM)
            0x8d08_0000, // lw  $t0, 0($t0) (reads unestablished cold SP word)
            0x1100_0003, // beq $t0, $zero, +3 (skip store on canonical 0 fill)
            0x0000_0000, // nop
            0x3c09_8000, // lui $t1, 0x8000
            0xad28_0600, // sw  $t0, 0x0600($t1) (contrast-only store to guard)
            0x0200_f825, // or  $ra, $s0, $zero
            0x03e0_0008, // jr  $ra
            0x0000_0000, // nop
        ]);
        let payload = [returns(7), 0x03e0_0008, 0];
        let rom = rom_with_boot_and_payload(&boot, &payload);
        let config = BootCaptureConfigV1::stop_at_first_launch(4_096);

        let (receipt, run) = two_run_boot_capture_with_trace(&rom, config).unwrap();
        assert!(
            !run.guest_written.get((guard_pa >> 2) as usize),
            "contrast-only write must not contaminate canonical.guest_written"
        );
        assert!(
            run.observation.was_phys_word_written(guard_pa),
            "contrast-only write must be conservatively unioned into observation"
        );

        let mut facts = FactDb::new();
        let admission = admit_boot_capture_receipt_reconciled(&rom, &mut facts, &receipt).unwrap();
        assert!(admission.observation.was_phys_word_written(guard_pa));
        assert!(!admission.observation.has_unobservable_jump_chain_fetch());
    }

    #[test]
    fn jump_chain_fetch_marks_observation_unobservable_and_disables_guarded_exits() {
        // Synthetic ROM that loads a payload via PI DMA and executes a
        // branch-in-delay-slot jump chain (`j +2` with `j +3` in its delay
        // slot). `semantic::jump_chain` fetches a target word outside the
        // 2-word fast-run slice, so observation must mark
        // `unobservable_jump_chain_fetch` and fail closed on guarded exits.
        let mut boot = vec![0x03e0_8025]; // or $s0, $ra, $zero
        boot.extend(pi_transfer(0x0020_0000, 0x1000_2000, 0x40, PI_WR_LEN));
        boot.extend(call(0));
        let chain_base = 0x8000_0400 + (boot.len() as u32) * 4;
        let target_a = chain_base + 8;
        let target_b = chain_base + 12;
        boot.extend([
            0x0800_0000 | ((target_a >> 2) & 0x03ff_ffff), // j target_a
            0x0800_0000 | ((target_b >> 2) & 0x03ff_ffff), // delay slot: j target_b (jump chain!)
            0x0000_0000,                                   // target_a: nop (fetched inside jump_chain)
            0x0200_f825,                                   // target_b: or $ra, $s0, $zero
            0x03e0_0008,                                   // jr $ra
            0x0000_0000,                                   // nop
        ]);
        let payload = [returns(1), 0x03e0_0008, 0];
        let rom = rom_with_boot_and_payload(&boot, &payload);
        let config = BootCaptureConfigV1::stop_at_first_launch(4_096);
        let receipt = run_deterministic_boot_capture(&rom, config).unwrap();
        let mut facts = FactDb::new();
        let admission = admit_boot_capture_receipt_reconciled(&rom, &mut facts, &receipt).unwrap();
        assert!(
            admission.observation.has_unobservable_jump_chain_fetch(),
            "branch-in-delay-slot jump chain must flag unobservable_jump_chain_fetch"
        );
        assert!(
            admission.observation.was_phys_range_executed(0x0040_2000, 0x0040_3000),
            "unobservable jump-chain observation must fail closed on range execution checks"
        );
    }

    #[test]
    fn real_boot_capture_observation_admits_guarded_exit_only_when_guard_unwritten() {
        use crate::closure::{
            guarded_unmapped_exits_v1, unsupported_destination_audit_v1, BankCodeView,
        };
        use crate::facts::executable_range_subject;
        use crate::snapshot::{compose_materialized_bank_v1, MaterializedBankInput};

        const UNMAPPED_TARGET: u32 = 0x8040_2000;
        const GUARD_VA: u32 = 0x8000_0600;
        let make_rom = |write_guard_during_boot: bool| {
            let mut boot = vec![0x03e0_8025]; // or $s0, $ra, $zero
            boot.extend(pi_transfer(0x0020_0000, 0x1000_2000, 0x40, PI_WR_LEN));
            boot.extend(call(0));
            if write_guard_during_boot {
                boot.extend([
                    0x3c08_8000, // lui $t0, 0x8000
                    0xad00_0600, // sw  $zero, 0x0600($t0) (writes guard even with 0!)
                ]);
            }
            // Guarded call block at end of boot:
            //   lui $v0, 0x8000
            //   lw  $v0, 0x0600($v0)
            //   beq $v0, $zero, +3 (skips jal unmapped)
            //   nop
            //   jal UNMAPPED_TARGET
            //   nop
            //   or  $ra, $s0, $zero
            //   jr  $ra
            //   nop
            boot.extend([
                0x3c02_8000,
                0x8c42_0600,
                0x1040_0003,
                0x0000_0000,
                0x0c00_0000 | ((UNMAPPED_TARGET >> 2) & 0x03ff_ffff),
                0x0000_0000,
                0x0200_f825,
                0x03e0_0008,
                0x0000_0000,
            ]);
            let payload = [returns(3), 0x03e0_0008, 0];
            rom_with_boot_and_payload(&boot, &payload)
        };

        for (write_guard, expect_admitted) in [(false, true), (true, false)] {
            let rom = make_rom(write_guard);
            let config = BootCaptureConfigV1::stop_at_first_launch(4_096);
            let receipt = run_deterministic_boot_capture(&rom, config).unwrap();
            let mut facts = FactDb::new();
            let boot_len = 0x1000u32;
            let mapping = facts.insert(Fact::RomMapping {
                bank: BOOT_BANK.into(),
                rom_space: RomAddressSpace::Physical,
                rom_start: 0x1000,
                rom_end: 0x1000 + boot_len,
                va_start: 0x8000_0400,
                va_end: 0x8000_0400 + boot_len,
            });
            facts
                .conclude("bank:boot", ProofState::Proven, vec![mapping], "test")
                .unwrap();
            let exec = facts.insert(Fact::ExecutableRange {
                bank: BOOT_BANK.into(),
                va_start: 0x8000_0400,
                va_end: 0x8000_0400 + boot_len,
            });
            facts
                .conclude(
                    executable_range_subject(BOOT_BANK, 0x8000_0400, 0x8000_0400 + boot_len),
                    ProofState::Proven,
                    vec![exec],
                    "test",
                )
                .unwrap();
            let entry = BankAddr::new(BOOT_BANK, 0x8000_0400);
            let claim = facts.insert(Fact::FunctionEntryClaim {
                target: entry.clone(),
                detector: CandidateDetector::HardwareEntrypoint,
                evidence: FunctionEntryEvidence::RomHeaderEntrypoint,
                proposed_state: ProofState::Proven,
            });
            facts
                .conclude(
                    function_entry_subject(&entry),
                    ProofState::Proven,
                    vec![claim],
                    "test",
                )
                .unwrap();
            let admission =
                admit_boot_capture_receipt_reconciled(&rom, &mut facts, &receipt).unwrap();

            let boot_bytes = &rom.bytes[0x1000..0x2000];
            let snap = compose_materialized_bank_v1(
                &rom,
                &facts,
                MaterializedBankInput {
                    bank: BOOT_BANK,
                    va_start: 0x8000_0400,
                    bytes: boot_bytes,
                    seed_roots: &[0x8000_0400],
                },
            )
            .unwrap();
            let audit = unsupported_destination_audit_v1(std::slice::from_ref(&snap));
            let admitted = guarded_unmapped_exits_v1(
                std::slice::from_ref(&snap),
                &audit,
                &[BankCodeView {
                    bank: BOOT_BANK,
                    va_start: 0x8000_0400,
                    bytes: boot_bytes,
                    is_resident_boot: true,
                }],
                Some(&admission.observation),
            );
            if expect_admitted {
                assert_eq!(admitted.len(), 1, "clean capture must admit guarded exit");
                assert_eq!(admitted[0].destination_va, UNMAPPED_TARGET);
                assert_eq!(admitted[0].guard_word_vas, vec![GUARD_VA]);
            } else {
                assert!(
                    admitted.is_empty(),
                    "capture-written guard word must reject guarded exit: {admitted:?}"
                );
            }
        }
    }

    #[test]
    fn dom1_addr3_open_bus_pi_dma_returns_ad16_pattern_advances_addresses_and_sets_pi_intr() {
        const CART_START: u32 = 0x1fff_e000;
        const DRAM_START: u32 = 0x000d_acc0;
        const LEN: u32 = 0x80;

        // Direct unit check on apply_synchronous_pi_dma.
        let mut storage = vec![0u8; MAX_BOOT_CAPTURE_RDRAM_BYTES as usize];
        let mut mem = Rdram::new(&mut storage);
        let dma = PendingPiDma {
            dram_phys: DRAM_START,
            cart_addr: CART_START,
            len: LEN,
            direction: DmaDirection::ToRdram,
        };
        let next = apply_synchronous_pi_dma(&[], &mut mem, &mut [0; 128], dma)
            .expect("Domain-1 Address-3 ToRdram DMA must succeed");
        assert_eq!(next.cart, CART_START + LEN);
        assert_eq!(next.dram, DRAM_START + LEN);
        let raw = mem.as_mut_slice();
        for idx in 0..(LEN / 2) {
            let addr = (DRAM_START + idx * 2) as usize;
            let expected = (0xe000u16.wrapping_add((idx * 2) as u16)).to_be_bytes();
            assert_eq!(
                [raw[addr ^ 3], raw[(addr + 1) ^ 3]],
                expected,
                "halfword mismatch at offset {:#x}",
                idx * 2
            );
        }

        // End-to-end boot-capture check: verify exact AD16 pattern, address
        // advancement, and MI_INTR_PI latching inside the captured guest run.
        let load_imm = |reg: u32, val: u32| -> [u32; 2] {
            [
                0x3c00_0000 | (reg << 16) | (val >> 16),
                0x3400_0000 | (reg << 21) | (reg << 16) | (val & 0xffff),
            ]
        };
        let mut boot = Vec::<u32>::new();
        let mut fail_branches = Vec::<usize>::new();
        let emit_bne_fail = |boot: &mut Vec<u32>, patches: &mut Vec<usize>, rs: u32, rt: u32| {
            patches.push(boot.len());
            boot.push(0x1400_0000 | (rs << 21) | (rt << 16)); // bne rs, rt, fail (patched)
            boot.push(0x0000_0000); // nop
        };

        // Clear any prior PI interrupt, then run PI_WR_LEN from 0x1fffe000 -> 0xdacc0, len 0x80.
        boot.extend_from_slice(&[
            0x3c08_a460, // lui $t0, 0xa460
            0x2409_0002, // addiu $t1, $zero, 2 (PI_CLR_INTR)
            0xad09_0010, // sw $t1, 0x10($t0)
        ]);
        boot.extend(pi_transfer(DRAM_START, CART_START, LEN, PI_WR_LEN));

        // Verify PI_DRAM_ADDR == 0x000d_ad40 and PI_CART_ADDR == 0x1fff_e080.
        boot.push(0x8d0a_0000); // lw $t2, 0x00($t0) (PI_DRAM_ADDR)
        boot.extend_from_slice(&load_imm(11, DRAM_START + LEN)); // $t3
        emit_bne_fail(&mut boot, &mut fail_branches, 10, 11);

        boot.push(0x8d0a_0004); // lw $t2, 0x04($t0) (PI_CART_ADDR)
        boot.extend_from_slice(&load_imm(11, CART_START + LEN)); // $t3
        emit_bne_fail(&mut boot, &mut fail_branches, 10, 11);

        // Verify MI_INTR & MI_INTR_PI (0x10) == 0x10.
        boot.extend_from_slice(&[
            0x3c08_a430, // lui $t0, 0xa430
            0x8d0a_0008, // lw  $t2, 0x08($t0) (MI_INTR)
            0x314a_0010, // andi $t2, $t2, 0x0010
            0x240b_0010, // addiu $t3, $zero, 0x0010
        ]);
        emit_bne_fail(&mut boot, &mut fail_branches, 10, 11);

        // Verify all 32 words at [0x800d_acc0, 0x800d_ad40) equal e000e002, e004e006, ..., e07ce07e.
        boot.extend_from_slice(&load_imm(10, 0x8000_0000 | DRAM_START)); // $t2 = ptr
        boot.extend_from_slice(&load_imm(11, 0x8000_0000 | (DRAM_START + LEN))); // $t3 = end
        boot.extend_from_slice(&load_imm(12, 0xe000_e002)); // $t4 = expected word
        boot.extend_from_slice(&load_imm(13, 0x0004_0004)); // $t5 = word step
        let loop_idx = boot.len();
        boot.push(0x8d4e_0000); // lw $t6, 0($t2)
        emit_bne_fail(&mut boot, &mut fail_branches, 14, 12);
        boot.push(0x254a_0004); // addiu $t2, $t2, 4
        boot.push(0x018d_6021); // addu $t4, $t4, $t5
        let back_offset = (loop_idx as i32 - (boot.len() as i32 + 1)) as u16;
        boot.push(0x154b_0000 | u32::from(back_offset)); // bne $t2, $t3, loop
        boot.push(0x0000_0000); // nop

        // All assertions passed: DMA and enter RETURNING_PAYLOAD so capture materializes a bank.
        boot.extend_from_slice(&PAYLOAD_DMA);
        boot.extend_from_slice(&ENTER_PAYLOAD);

        let fail_idx = boot.len();
        boot.extend_from_slice(&[0x03e0_0008, 0x0000_0000]); // jr $ra; nop
        for patch_idx in fail_branches {
            let rel = (fail_idx as i32 - (patch_idx as i32 + 1)) as u16;
            boot[patch_idx] |= u32::from(rel);
        }

        let rom = rom_with_boot_and_payload(&boot, &RETURNING_PAYLOAD);
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(4_096),
        )
        .expect("Domain-1 Address-3 open-bus PI DMA guest checks must capture cleanly");
        assert_eq!(receipt.banks.len(), 1);
        assert_eq!(receipt.banks[0].va_start, 0x8020_0000);
    }

    #[test]
    fn dom1_addr3_open_bus_dma_wraps_low_halfword_while_programmed_reads_repeat_halfword() {
        let load_imm = |reg: u32, val: u32| -> [u32; 2] {
            [
                0x3c00_0000 | (reg << 16) | (val >> 16),
                0x3400_0000 | (reg << 21) | (reg << 16) | (val & 0xffff),
            ]
        };
        let mut boot = Vec::<u32>::new();
        let mut fail_branches = Vec::<usize>::new();
        let emit_bne_fail = |boot: &mut Vec<u32>, patches: &mut Vec<usize>, rs: u32, rt: u32| {
            patches.push(boot.len());
            boot.push(0x1400_0000 | (rs << 21) | (rt << 16));
            boot.push(0x0000_0000);
        };

        // 1. DMA crossing 0x1fff_fffc -> 0x2000_0004 (fffc fffe 0000 0002).
        boot.extend(pi_transfer(0x000d_ad00, 0x1fff_fffc, 8, PI_WR_LEN));
        boot.push(0x8d0a_0004); // lw $t2, 4($t0) (PI_CART_ADDR)
        boot.extend_from_slice(&load_imm(11, 0x2000_0004));
        emit_bne_fail(&mut boot, &mut fail_branches, 10, 11);

        boot.extend_from_slice(&load_imm(12, 0x800d_ad00));
        boot.push(0x8d8a_0000); // lw $t2, 0($t4)
        boot.extend_from_slice(&load_imm(11, 0xfffc_fffe));
        emit_bne_fail(&mut boot, &mut fail_branches, 10, 11);

        boot.push(0x8d8a_0004); // lw $t2, 4($t4)
        boot.extend_from_slice(&load_imm(11, 0x0000_0002));
        emit_bne_fail(&mut boot, &mut fail_branches, 10, 11);

        // 2. DMA crossing an interior 64 KiB boundary 0x1fdf_fffc -> 0x1fe0_0004.
        boot.extend(pi_transfer(0x000d_ad10, 0x1fdf_fffc, 8, PI_WR_LEN));
        boot.extend_from_slice(&load_imm(12, 0x800d_ad10));
        boot.push(0x8d8a_0000);
        boot.extend_from_slice(&load_imm(11, 0xfffc_fffe));
        emit_bne_fail(&mut boot, &mut fail_branches, 10, 11);
        boot.push(0x8d8a_0004);
        boot.extend_from_slice(&load_imm(11, 0x0000_0002));
        emit_bne_fail(&mut boot, &mut fail_branches, 10, 11);

        // 3. Programmed CPU reads from 0xbfff_fffc and 0xbfdf_fffc retain repeated-halfword
        //    behavior (0xfffc_fffc), distinct from DMA's incrementing 0xfffc_fffe.
        for addr in [0xbfff_fffcu32, 0xbfdf_fffc] {
            boot.extend_from_slice(&load_imm(12, addr));
            boot.push(0x8d8a_0000); // lw $t2, 0($t4)
            boot.extend_from_slice(&load_imm(11, 0xfffc_fffc));
            emit_bne_fail(&mut boot, &mut fail_branches, 10, 11);
        }

        boot.extend_from_slice(&PAYLOAD_DMA);
        boot.extend_from_slice(&ENTER_PAYLOAD);

        let fail_idx = boot.len();
        boot.extend_from_slice(&[0x03e0_0008, 0x0000_0000]);
        for patch_idx in fail_branches {
            let rel = (fail_idx as i32 - (patch_idx as i32 + 1)) as u16;
            boot[patch_idx] |= u32::from(rel);
        }

        let rom = rom_with_boot_and_payload(&boot, &RETURNING_PAYLOAD);
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(4_096),
        )
        .expect("low-halfword wrap and distinct programmed-read checks must pass");
        assert_eq!(receipt.banks.len(), 1);
        assert_eq!(receipt.banks[0].va_start, 0x8020_0000);
    }

    #[test]
    fn dom1_addr3_pi_dma_preserves_pif_cross_window_rdram_and_high_address_refusals() {
        use PiBusTarget::Dom1Addr3;

        // Decode checks: Domain-1 Address-3 covers 0x1fd0_0000..0x8000_0000 only;
        // PIF space and raw high addresses never decode or mirror ROM/save.
        assert_eq!(
            PiBusTarget::decode(0x1fd0_0000),
            Some(Dom1Addr3(Dom1Addr3Offset(0)))
        );
        assert_eq!(
            PiBusTarget::decode(0x1fff_e000),
            Some(Dom1Addr3(Dom1Addr3Offset(0x002f_e000)))
        );
        assert_eq!(
            PiBusTarget::decode(0x7fff_fffe),
            Some(Dom1Addr3(Dom1Addr3Offset(0x602f_fffe)))
        );
        for refused_addr in [
            0x1fc0_0000u32,
            0x1fc0_07c0,
            0x1fcf_fffe,
            0x8000_0000,
            0xa801_0000,
            0xb000_2000,
        ] {
            assert_eq!(
                PiBusTarget::decode(refused_addr),
                None,
                "address {refused_addr:#x} must stay refused"
            );
        }

        // Exact upper-edge transfer fits; crossing by even 1 byte (or odd length rounding past end) refuses.
        assert!(PiBusTarget::decode_transfer(0x7fff_fffe, 2).is_some());
        assert!(PiBusTarget::decode_transfer(0x7fff_fffe, 4).is_none());

        let rom = vec![0xabu8; 0x10_0000];
        let mut storage = vec![0u8; MAX_BOOT_CAPTURE_RDRAM_BYTES as usize];
        let mut mem = Rdram::new(&mut storage);

        // Valid upper-edge 2-byte transfer lands [0xff, 0xfe].
        let ok = apply_synchronous_pi_dma(
            &rom,
            &mut mem,
            &mut [0; 128],
            PendingPiDma {
                dram_phys: 0x0001_0000,
                cart_addr: 0x7fff_fffe,
                len: 2,
                direction: DmaDirection::ToRdram,
            },
        )
        .expect("upper-edge Domain-1 Address-3 transfer must fit");
        assert_eq!(ok.cart, 0x8000_0000);
        let raw = mem.as_mut_slice();
        assert_eq!([raw[0x0001_0000 ^ 3], raw[0x0001_0001 ^ 3]], [0xff, 0xfe]);

        // Every disallowed case must fail closed with InvalidPiDma.
        for (cart_addr, dram_phys, len, direction, label) in [
            // PIF space
            (0x1fc0_0000u32, 0x0001_0000u32, 4u32, DmaDirection::ToRdram, "PIF ROM"),
            (0x1fc0_07c0, 0x0001_0000, 4, DmaDirection::ToRdram, "PIF RAM"),
            // Ranges crossing save/ROM/PIF/Dom1Addr3 boundaries
            (0x0fff_fffe, 0x0001_0000, 4, DmaDirection::ToRdram, "save->ROM"),
            (0x1fbf_fffe, 0x0001_0000, 4, DmaDirection::ToRdram, "ROM->PIF"),
            (0x1fcf_fffe, 0x0001_0000, 4, DmaDirection::ToRdram, "PIF->Dom1Addr3"),
            (0x7fff_fffe, 0x0001_0000, 4, DmaDirection::ToRdram, "Dom1Addr3->high"),
            (0x7fff_fffe, 0x0001_0000, 3, DmaDirection::ToRdram, "Dom1Addr3 odd-round->high"),
            // Overflowing 8 MiB RDRAM
            (
                0x1fff_e000,
                MAX_BOOT_CAPTURE_RDRAM_BYTES - 4,
                8,
                DmaDirection::ToRdram,
                "RDRAM overflow",
            ),
            // Raw high addresses must never mirror ROM or save
            (0x8000_0000, 0x0001_0000, 8, DmaDirection::ToRdram, "raw 0x8000_0000"),
            (0xa801_0000, 0x0001_0000, 8, DmaDirection::ToRdram, "raw KSEG1 save alias"),
            (0xb000_2000, 0x0001_0000, 8, DmaDirection::ToRdram, "raw KSEG1 ROM alias"),
            // PI_RD_LEN (FromRdram) into Domain-1 Address-3 remains refused
            (0x1fff_e000, 0x0001_0000, 8, DmaDirection::FromRdram, "FromRdram Dom1Addr3"),
        ] {
            let err = apply_synchronous_pi_dma(
                &rom,
                &mut mem,
                &mut [0; 128],
                PendingPiDma {
                    dram_phys,
                    cart_addr,
                    len,
                    direction,
                },
            )
            .expect_err(label);
            assert!(
                matches!(err, BootCaptureError::InvalidPiDma { .. }),
                "{label}: expected InvalidPiDma, got {err:?}"
            );
        }

        // End-to-end PI_RD_LEN targeting 0x1fff_e000 faults loudly at MMIO write.
        let mut rd_boot = pi_transfer(0x0001_0000, 0x1fff_e000, 8, PI_RD_LEN);
        rd_boot.extend_from_slice(&[0x03e0_0008, 0x0000_0000]);
        let rd_err = run_deterministic_boot_capture(
            &rom_with_boot_and_payload(&rd_boot, &[]),
            BootCaptureConfigV1::stop_at_first_launch(256),
        )
        .unwrap_err();
        assert!(
            matches!(rd_err, BootCaptureError::ExecutionFault { .. }),
            "expected ExecutionFault for PI_RD_LEN to Dom1Addr3, got {rd_err:?}"
        );
    }

    #[test]
    fn captured_caller_four_conditional_jals_into_shared_slot_resolves_with_four_generations() {
        use crate::catalog_transfer_fixed_point::{
            compose_catalog_bound_direct_transfer_fixed_point_with_boot_captures_v1,
            CatalogTransferFixedPointLimitsV1,
        };
        use crate::dense_aot_pack::{build_dense_aot_pack_v1, DenseAotGenerationInput};
        use crate::generation_topology::{
            boot_capture_generation_id_v1, build_generation_topology_with_boot_captures_v1,
        };
        use crate::runtime_generation_catalog::build_backed_dense_generation_catalog_with_boot_captures_v1;
        use fn64_cpu_runtime::GenerationLookupError;

        const BOOT_START: u32 = 0x8000_0400;
        const CALLER_VA: u32 = 0x800d_0000;
        const CALLER_PA: u32 = 0x000d_0000;
        const CALLER_ROM: usize = 0x2000;
        const CALLER_LEN: u32 = 0x100;
        const SLOT_VA: u32 = 0x802b_7000;
        const SLOT_PA: u32 = 0x002b_7000;
        const SLOT_LEN: u32 = 0x200;
        const TARGETS: [u32; 4] = [0x802b_7000, 0x802b_71d4, 0x802b_71c8, 0x802b_71e8];
        const IMAGE_ROMS: [usize; 4] = [0x3000, 0x3200, 0x3400, 0x3600];

        // Captured caller at 0x800d_0000 dispatches on $a0 in {0,1,2,3} via 4
        // conditional JALs into shared slot 0x802b_7000; $a0 >= 4 skips all 4.
        let mut caller_words = vec![
            0x03e0_8825u32, // or $s1, $ra, $zero
        ];
        for (idx, &target) in TARGETS.iter().enumerate() {
            let jal_word = 0x0c00_0000 | ((target >> 2) & 0x03ff_ffff);
            caller_words.extend_from_slice(&[
                0x2409_0000 | (idx as u32), // addiu $t1, $zero, idx
                0x1489_0003,                // bne $a0, $t1, +3 (skip jal + nop + nop)
                0x0000_0000,                // nop
                jal_word,                   // jal target
                0x0000_0000,                // nop
                0x0000_0000,                // nop
            ]);
        }
        caller_words.extend_from_slice(&[
            0x0220_f825, // or $ra, $s1, $zero
            0x03e0_0008, // jr $ra
            0x0000_0000, // nop
        ]);

        let build_rom = |materialize_all_four: bool| -> NormalizedRom {
            let mut raw = vec![0u8; 0x4000];
            put_u32(&mut raw, 0x00, 0x8037_1240);
            put_u32(&mut raw, 0x08, BOOT_START);

            let mut boot = vec![0x03e0_8025u32]; // or $s0, $ra, $zero
            boot.extend(pi_transfer(
                CALLER_PA,
                0x1000_0000 + CALLER_ROM as u32,
                CALLER_LEN,
                PI_WR_LEN,
            ));
            let jal_caller = 0x0c00_0000 | ((CALLER_VA >> 2) & 0x03ff_ffff);
            if materialize_all_four {
                for (idx, &img_rom) in IMAGE_ROMS.iter().enumerate() {
                    boot.extend(pi_transfer(
                        SLOT_PA,
                        0x1000_0000 + img_rom as u32,
                        SLOT_LEN,
                        PI_WR_LEN,
                    ));
                    boot.extend_from_slice(&[
                        0x2404_0000 | (idx as u32), // addiu $a0, $zero, idx
                        jal_caller,
                        0x0000_0000,
                    ]);
                }
            } else {
                // Execute the captured caller with $a0 = 4 so the slot stays unloaded.
                boot.extend_from_slice(&[
                    0x2404_0004, // addiu $a0, $zero, 4
                    jal_caller,
                    0x0000_0000,
                ]);
            }
            boot.extend_from_slice(&[
                0x0200_f825, // or $ra, $s0, $zero
                0x03e0_0008, // jr $ra
                0x0000_0000, // nop
            ]);
            for (i, &w) in boot.iter().enumerate() {
                put_u32(&mut raw, 0x1000 + i * 4, w);
            }
            for (i, &w) in caller_words.iter().enumerate() {
                put_u32(&mut raw, CALLER_ROM + i * 4, w);
            }
            for (idx, (&img_rom, &target)) in IMAGE_ROMS.iter().zip(&TARGETS).enumerate() {
                let offset = (target - SLOT_VA) as usize;
                let ret_val = 0x11 * (idx as u32 + 1);
                put_u32(&mut raw, img_rom + offset, returns(ret_val));
                put_u32(&mut raw, img_rom + offset + 4, 0x03e0_0008); // jr $ra
                put_u32(&mut raw, img_rom + offset + 8, 0x0000_0000); // nop
                // Distinct trailing signature word so all 4 images differ cleanly.
                put_u32(&mut raw, img_rom + (SLOT_LEN as usize - 4), 0x1234_0000 | (idx as u32 + 1));
            }
            normalize(&raw).unwrap()
        };

        // 1. Negative baseline: unloaded shared slot leaves all 4 conditional JALs unsupported.
        let baseline_rom = build_rom(false);
        let baseline_receipt = run_deterministic_boot_capture(
            &baseline_rom,
            BootCaptureConfigV1::stop_at_first_launch(8_192),
        )
        .expect("unloaded-slot caller capture must succeed");
        assert_eq!(baseline_receipt.banks.len(), 1);
        assert_eq!(baseline_receipt.banks[0].va_start, CALLER_VA);

        let mut baseline_facts = crate::run_discovery_auto(&baseline_rom.bytes).unwrap().facts;
        seed_synthetic_boot_bank_facts(&mut baseline_facts);
        admit_boot_capture_receipt(&baseline_rom, &mut baseline_facts, &baseline_receipt).unwrap();
        let boot_roots = [BOOT_START];
        let baseline_composed = compose_materialized_banks_validated_v2_with_limits(
            &baseline_rom,
            &baseline_facts,
            &[
                MaterializedBankInput {
                    bank: BOOT_BANK,
                    va_start: BOOT_START,
                    bytes: &baseline_rom.bytes[0x1000..0x2000],
                    seed_roots: &boot_roots,
                },
                MaterializedBankInput {
                    bank: &baseline_receipt.banks[0].bank,
                    va_start: baseline_receipt.banks[0].va_start,
                    bytes: &baseline_receipt.banks[0].bytes,
                    seed_roots: &baseline_receipt.banks[0].seed_roots,
                },
            ],
            MultiBankCompositionLimits::default(),
        )
        .unwrap();
        let baseline_board = scoreboard(baseline_composed.snapshots());
        assert_eq!(
            baseline_board.unsupported, 4,
            "4 conditional JALs into unloaded shared slot must report 4 unsupported destinations"
        );
        let unsupported_vas: BTreeSet<u32> =
            classified_destinations(baseline_composed.snapshots())
                .into_iter()
                .filter(|d| d.reason == DestinationReason::OutsideAllMappings)
                .map(|d| d.va)
                .collect();
        assert_eq!(unsupported_vas, TARGETS.into_iter().collect::<BTreeSet<_>>());

        // 2. Positive resolution: materializing all 4 independently proven overlapping
        //    generations into 0x802b_7000 achieves u=0 with generation-correct dispatch.
        let full_rom = build_rom(true);
        let full_receipt = run_deterministic_boot_capture(
            &full_rom,
            BootCaptureConfigV1::stop_at_first_launch(16_384),
        )
        .expect("four-generation shared-slot capture must succeed");
        assert_eq!(full_receipt.banks.len(), 5);
        assert_eq!(full_receipt.superseded_banks, 3);

        let slot_banks: Vec<&BootCaptureBankV1> = full_receipt
            .banks
            .iter()
            .filter(|b| b.va_start == SLOT_VA)
            .collect();
        assert_eq!(slot_banks.len(), 4);
        for (gen, (&bank, &target)) in slot_banks.iter().zip(&TARGETS).enumerate() {
            assert_eq!(bank.generation, gen as u32);
            assert_eq!(bank.seed_roots, vec![target]);
        }

        let mut full_facts = crate::run_discovery_auto(&full_rom.bytes).unwrap().facts;
        seed_synthetic_boot_bank_facts(&mut full_facts);
        admit_boot_capture_receipt(&full_rom, &mut full_facts, &full_receipt).unwrap();

        let dense_pack = build_dense_aot_pack_v1(
            &full_rom,
            &[DenseAotGenerationInput {
                name: BOOT_BANK,
                source_rom_start: 0x1000,
                source_rom_end: 0x2000,
                load_start: BOOT_START,
                text_start: BOOT_START,
                text_end: BOOT_START + 0x1000,
                data_start: BOOT_START + 0x1000,
                data_end: BOOT_START + 0x1000,
                bss_start: BOOT_START + 0x1000,
                bss_end: BOOT_START + 0x1000,
            }],
        )
        .unwrap();
        let topology = build_generation_topology_with_boot_captures_v1(
            &full_rom,
            &dense_pack,
            BOOT_BANK,
            b"fn64:test-dom1-four-gen:v1:",
            &[],
            &full_receipt.banks,
        )
        .unwrap();
        let mut catalog = build_backed_dense_generation_catalog_with_boot_captures_v1(
            &full_rom,
            &dense_pack,
            &topology,
            &full_receipt.banks,
        )
        .unwrap();

        let mut inputs = vec![MaterializedBankInput {
            bank: BOOT_BANK,
            va_start: BOOT_START,
            bytes: &full_rom.bytes[0x1000..0x2000],
            seed_roots: &boot_roots,
        }];
        for bank in &full_receipt.banks {
            inputs.push(MaterializedBankInput {
                bank: &bank.bank,
                va_start: bank.va_start,
                bytes: &bank.bytes,
                seed_roots: &bank.seed_roots,
            });
        }

        let fixed_point = compose_catalog_bound_direct_transfer_fixed_point_with_boot_captures_v1(
            &full_rom,
            &full_facts,
            &inputs,
            &dense_pack,
            &topology,
            &catalog,
            &full_receipt.banks,
            CatalogTransferFixedPointLimitsV1::default(),
        )
        .unwrap();
        assert_eq!(
            scoreboard(fixed_point.validated().snapshots()).unsupported,
            0,
            "four materialized generations must close all 4 shared-slot JALs to u=0"
        );

        // Verify generation-correct dispatch on Rdram: unloaded slot fails closed,
        // and each loaded image activates its exact distinct generation.
        let mut storage = vec![0u8; RDRAM_LEN];
        {
            let mem = Rdram::new(&mut storage);
            assert!(matches!(
                catalog.activate_for_fetch(GuestPc::new(TARGETS[0]), &mem),
                Err(GenerationLookupError::NoGenerationMatched { .. })
            ));
        }
        let mut seen_generations = BTreeSet::new();
        for (idx, (&bank, &target)) in slot_banks.iter().zip(&TARGETS).enumerate() {
            if idx > 0 {
                let retired = catalog
                    .invalidate_physical_write(SLOT_PA, SLOT_PA + SLOT_LEN)
                    .unwrap();
                assert_eq!(retired.len(), 1);
            }
            for (i, &byte) in bank.bytes.iter().enumerate() {
                storage[(SLOT_PA as usize + i) ^ 3] = byte;
            }
            let mem = Rdram::new(&mut storage);
            let resolved = catalog
                .activate_for_fetch(GuestPc::new(target), &mem)
                .expect("loaded slot generation must activate cleanly");
            assert_eq!(
                resolved.generation.get(),
                boot_capture_generation_id_v1(&full_rom.sha256, bank)
            );
            assert_eq!(
                catalog.resolve_active(GuestPc::new(target)),
                Ok(resolved.entry)
            );
            assert!(
                seen_generations.insert(resolved.generation.get()),
                "each of the 4 slot images must dispatch to a distinct generation"
            );
        }
        assert_eq!(seen_generations.len(), 4);
    }
}
