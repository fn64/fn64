//! Simulation-thread-only capability-scoped WASM extension driver seam
//! (Tier 3 M4.1–M4.3).
//!
//! `fn64-abi` intentionally carries ZERO dependency on any WebAssembly
//! interpreter. The shell constructs a concrete [`ExtensionRuntimeAdapter`]
//! when built with `wasm-extensions` and installs it here on the simulation
//! thread alongside M1 memory rules. When unarmed, every hot path reduces to a
//! single thread-local `Cell<bool>` check with zero behavioral or wire delta.

pub mod checkpoint;

#[cfg(test)]
mod tests;

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::fmt;

use fn64_runtime::rdram::DEFAULT_RDRAM_SIZE;
use fn64_runtime::{Cycles, EmulatedInstant};
use sha2::{Digest, Sha256};

use crate::memory_rules::{
    commit_single_coherent_rdram_write, is_executable_physical_range, is_netplay_session_active,
    snapshot_coherent_rdram, writer_spans_overlap_m1, MemoryRuleError, MemoryRuleWidth,
    RdramRuleAddress,
};
use crate::with_host;

pub use checkpoint::{
    chain_event_digest, EventDigestPayload, ExtensionCheckpoint, ExtensionCheckpointError,
    EXTENSION_CHECKPOINT_LEN, EXTENSION_CHECKPOINT_VERSION,
};

/// Number of persistent private 32-bit state words (256 bytes).
pub const STATE_WORDS: usize = 64;

/// Maximum granted cells per extension.
pub const MAX_CELLS: usize = 64;

/// Maximum granted effects per extension.
pub const MAX_EFFECTS: usize = 16;

/// Maximum committed controller poll events permitted between VI boundaries
/// (including before the first VI).
pub const MAX_POLLS_PER_VI: u8 = 64;

/// Host range classifier version string folded into `fn64.extension.ranges.v1`.
pub const HOST_RANGE_CLASSIFIER_VERSION: &str = "fn64.host-data-ranges.v1";

/// Domain separation prefix for approved host data-range evidence digests.
pub const DOMAIN_EXTENSION_RANGES_V1: &[u8] = b"fn64.extension.ranges.v1\0";

/// Event kind delivered to an armed extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ExtensionEventKind {
    Vi = 1,
    Poll = 2,
}

impl ExtensionEventKind {
    pub const fn wire_tag(self) -> u8 {
        self as u8
    }

    pub const fn token(self) -> &'static str {
        match self {
            Self::Vi => "vi",
            Self::Poll => "poll",
        }
    }
}

/// Effect write action kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExtensionEffectAction {
    WriteOnce,
    Write,
}

impl ExtensionEffectAction {
    pub const fn token(self) -> &'static str {
        match self {
            Self::WriteOnce => "write-once",
            Self::Write => "write",
        }
    }
}

/// One validated physical RDRAM cell granted for VI snapshot reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtensionCellGrant {
    pub id: u16,
    pub address: RdramRuleAddress,
    pub width: MemoryRuleWidth,
}

impl ExtensionCellGrant {
    pub const fn physical_start(self) -> u32 {
        self.address.physical()
    }

    pub const fn physical_end(self) -> u32 {
        self.address.end_physical(self.width)
    }
}

/// One validated write effect bound strictly to a named cell grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtensionEffectGrant {
    pub id: u16,
    pub cell_id: u16,
    pub action: ExtensionEffectAction,
}

/// Positively classified, host-owned non-executable RDRAM data range.
///
/// A negative executable probe alone cannot prove future data ownership; every
/// granted extension cell must lie wholly inside a host-confirmed data range
/// that also remains disjoint from live executable mappings.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct HostConfirmedDataRange {
    pub start: u32,
    pub end: u32,
    pub owner_kind: String,
}

impl HostConfirmedDataRange {
    pub fn try_new(
        start: u32,
        end: u32,
        owner_kind: impl Into<String>,
    ) -> Result<Self, ExtensionError> {
        let owner_kind = owner_kind.into();
        if owner_kind.is_empty() {
            return Err(ExtensionError::InvalidConfig(
                "host-confirmed data range owner_kind must not be empty".into(),
            ));
        }
        if start >= end || end as usize > DEFAULT_RDRAM_SIZE {
            return Err(ExtensionError::InvalidConfig(format!(
                "host-confirmed data range {start:#010x}..{end:#010x} is invalid or out of RDRAM"
            )));
        }
        Ok(Self {
            start,
            end,
            owner_kind,
        })
    }

    pub const fn contains_span(&self, start: u32, end: u32) -> bool {
        start >= self.start && end <= self.end
    }
}

/// Compute `fn64.extension.ranges.v1` SHA-256 over the host classifier version
/// string and the sorted array of `(start u32be, exclusive end u32be, owner_kind str)`.
/// Uses an empty array when `ranges` is empty.
pub fn compute_extension_ranges_digest(
    ranges: &[HostConfirmedDataRange],
) -> Result<[u8; 32], ExtensionError> {
    let mut sorted = ranges.to_vec();
    sorted.sort_by(|a, b| {
        a.start
            .cmp(&b.start)
            .then_with(|| a.end.cmp(&b.end))
            .then_with(|| a.owner_kind.as_bytes().cmp(b.owner_kind.as_bytes()))
    });
    for range in &sorted {
        if range.owner_kind.is_empty()
            || range.start >= range.end
            || range.end as usize > DEFAULT_RDRAM_SIZE
        {
            return Err(ExtensionError::InvalidConfig(format!(
                "invalid host-confirmed data range {:#010x}..{:#010x}",
                range.start, range.end
            )));
        }
    }
    for pair in sorted.windows(2) {
        if pair[1].start < pair[0].end {
            return Err(ExtensionError::InvalidConfig(format!(
                "overlapping host-confirmed data ranges {:#010x}..{:#010x} and {:#010x}..{:#010x}",
                pair[0].start, pair[0].end, pair[1].start, pair[1].end
            )));
        }
    }

    let mut sha = Sha256::new();
    sha.update(DOMAIN_EXTENSION_RANGES_V1);
    let ver_len = u32::try_from(HOST_RANGE_CLASSIFIER_VERSION.len())
        .expect("classifier version len fits u32");
    sha.update(ver_len.to_be_bytes());
    sha.update(HOST_RANGE_CLASSIFIER_VERSION.as_bytes());
    let count = u32::try_from(sorted.len()).expect("range count fits u32");
    sha.update(count.to_be_bytes());
    for range in &sorted {
        sha.update(range.start.to_be_bytes());
        sha.update(range.end.to_be_bytes());
        let kind_len = u32::try_from(range.owner_kind.len()).expect("owner_kind len fits u32");
        sha.update(kind_len.to_be_bytes());
        sha.update(range.owner_kind.as_bytes());
    }
    Ok(sha.finalize().into())
}

/// Owned scalar input passed across the ABI-to-interpreter adapter boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionEventInput<'a> {
    pub kind: ExtensionEventKind,
    pub ordinal: u64,
    pub cycles: u64,
    pub cells: &'a [u16],
    pub pads: [u64; 4],
    pub state: [u32; STATE_WORDS],
    pub fired_effects_mask: u16,
}

/// One validated write effect staged by an extension on a VI boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtensionEmittedEffect {
    pub effect_id: u16,
    pub value: u16,
}

/// Owned scalar result returned by an [`ExtensionRuntimeAdapter`] on exit 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionEventOutput {
    pub next_state: [u32; STATE_WORDS],
    pub emitted_effect: Option<ExtensionEmittedEffect>,
}

/// Stable fault returned by an [`ExtensionRuntimeAdapter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionAdapterFault {
    pub fault_code: &'static str,
    pub detail: String,
}

/// Object-safe, simulation-thread-only execution adapter implemented by the
/// shell (or synthetic unit tests) over an admitted interpreter.
pub trait ExtensionRuntimeAdapter {
    fn on_event(
        &mut self,
        input: &ExtensionEventInput<'_>,
    ) -> Result<ExtensionEventOutput, ExtensionAdapterFault>;
}

/// Immutable configuration installed alongside an [`ExtensionRuntimeAdapter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionDriverConfig {
    /// Canonical `fn64.extension.v1` SHA-256 (`E`).
    pub extension_digest: [u8; 32],
    /// Module binary SHA-256.
    pub module_sha256: [u8; 32],
    pub allow_vi: bool,
    pub allow_poll: bool,
    pub allow_snapshot_cells: bool,
    pub allow_effect_write: bool,
    pub cells: Vec<ExtensionCellGrant>,
    pub effects: Vec<ExtensionEffectGrant>,
    pub confirmed_data_ranges: Vec<HostConfirmedDataRange>,
}

impl ExtensionDriverConfig {
    pub fn module_prefix(&self) -> String {
        encode_hex_prefix_12(&self.module_sha256)
    }

    pub fn write_once_mask(&self) -> u16 {
        let mut mask = 0u16;
        for effect in &self.effects {
            if effect.action == ExtensionEffectAction::WriteOnce {
                mask |= 1u16 << effect.id;
            }
        }
        mask
    }

    fn covers_cell(&self, cell: ExtensionCellGrant) -> bool {
        let start = cell.physical_start();
        let end = cell.physical_end();
        self.confirmed_data_ranges
            .iter()
            .any(|range| range.contains_span(start, end))
    }

    fn validate_static(&self) -> Result<(), ExtensionError> {
        if !self.allow_vi && !self.allow_poll {
            return Err(ExtensionError::InvalidConfig(
                "extension must declare at least one event (vi or poll)".into(),
            ));
        }
        if self.cells.len() > MAX_CELLS {
            return Err(ExtensionError::InvalidConfig(format!(
                "cell count {} exceeds limit {MAX_CELLS}",
                self.cells.len()
            )));
        }
        if self.effects.len() > MAX_EFFECTS {
            return Err(ExtensionError::InvalidConfig(format!(
                "effect count {} exceeds limit {MAX_EFFECTS}",
                self.effects.len()
            )));
        }
        if self.allow_snapshot_cells != !self.cells.is_empty() {
            return Err(ExtensionError::InvalidConfig(
                "snapshot.cells grant must match presence of declared cells".into(),
            ));
        }
        if self.allow_effect_write != !self.effects.is_empty() {
            return Err(ExtensionError::InvalidConfig(
                "effect.write grant must match presence of declared effects".into(),
            ));
        }
        if !self.effects.is_empty() && !self.allow_vi {
            return Err(ExtensionError::InvalidConfig(
                "effects require the event.vi grant".into(),
            ));
        }
        // Validate confirmed_data_ranges structure and disjointness.
        let _ = compute_extension_ranges_digest(&self.confirmed_data_ranges)?;

        for (idx, cell) in self.cells.iter().enumerate() {
            if usize::from(cell.id) != idx {
                return Err(ExtensionError::InvalidConfig(format!(
                    "cell IDs must be zero-based dense indices (expected {idx}, got {})",
                    cell.id
                )));
            }
            if !self.covers_cell(*cell) {
                return Err(ExtensionError::UnconfirmedDataRange {
                    cell_id: cell.id,
                    physical_start: cell.physical_start(),
                    physical_end: cell.physical_end(),
                });
            }
        }

        let mut effect_targets = BTreeSet::new();
        let mut writer_spans: Vec<(u32, u32, u16)> = Vec::with_capacity(self.effects.len());
        for (idx, effect) in self.effects.iter().enumerate() {
            if usize::from(effect.id) != idx {
                return Err(ExtensionError::InvalidConfig(format!(
                    "effect IDs must be zero-based dense indices (expected {idx}, got {})",
                    effect.id
                )));
            }
            let Some(&cell) = self.cells.get(usize::from(effect.cell_id)) else {
                return Err(ExtensionError::InvalidConfig(format!(
                    "effect {} references unknown cell {}",
                    effect.id, effect.cell_id
                )));
            };
            if !effect_targets.insert(effect.cell_id) {
                return Err(ExtensionError::InvalidConfig(format!(
                    "multiple effects target cell {}",
                    effect.cell_id
                )));
            }
            writer_spans.push((cell.physical_start(), cell.physical_end(), effect.id));
        }

        writer_spans.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        for pair in writer_spans.windows(2) {
            if pair[1].0 < pair[0].1 {
                return Err(ExtensionError::OverlappingWriterSpan {
                    physical_start: pair[1].0,
                    physical_end: pair[0].1.min(pair[1].1),
                });
            }
        }
        Ok(())
    }

    fn validate_against_live_session(&self) -> Result<(), ExtensionError> {
        let rdram_len = with_host(|host| {
            if host.runtime_rdram.is_null() {
                DEFAULT_RDRAM_SIZE
            } else {
                host.runtime_rdram_len.min(DEFAULT_RDRAM_SIZE)
            }
        });
        for range in &self.confirmed_data_ranges {
            if range.end as usize > rdram_len {
                return Err(ExtensionError::InvalidConfig(format!(
                    "host-confirmed data range {:#010x}..{:#010x} exceeds live RDRAM ({rdram_len:#x})",
                    range.start, range.end
                )));
            }
            if is_executable_physical_range(range.start, range.end) {
                return Err(ExtensionError::ExecutableAddressNotAllowed {
                    physical_start: range.start,
                    physical_end: range.end,
                });
            }
        }
        for cell in &self.cells {
            cell.address
                .validate_for(cell.width, rdram_len)
                .map_err(ExtensionError::MemoryRule)?;
            let start = cell.physical_start();
            let end = cell.physical_end();
            if !self.covers_cell(*cell) {
                return Err(ExtensionError::UnconfirmedDataRange {
                    cell_id: cell.id,
                    physical_start: start,
                    physical_end: end,
                });
            }
            if is_executable_physical_range(start, end) {
                return Err(ExtensionError::ExecutableAddressNotAllowed {
                    physical_start: start,
                    physical_end: end,
                });
            }
        }
        for effect in &self.effects {
            let cell = self.cells[usize::from(effect.cell_id)];
            let start = cell.physical_start();
            let end = cell.physical_end();
            if writer_spans_overlap_m1(start, end) {
                return Err(ExtensionError::OverlappingWriterSpan {
                    physical_start: start,
                    physical_end: end,
                });
            }
        }
        Ok(())
    }
}

/// Structured runtime fault recorded when an armed extension traps or violates
/// a boundary invariant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionFaultRecord {
    pub module_prefix: String,
    pub kind: ExtensionEventKind,
    pub ordinal: u64,
    pub fault_code: &'static str,
    pub detail: String,
}

impl fmt::Display for ExtensionFaultRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "WASM extension {} trapped on {} #{} [{}]: {}",
            self.module_prefix,
            self.kind.token(),
            self.ordinal,
            self.fault_code,
            self.detail
        )
    }
}

/// Typed error returned by extension installation, checkpointing, or execution.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExtensionError {
    #[error("WASM extensions are offline-only and cannot be combined with netplay")]
    DisallowedInNetplay,
    #[error("invalid extension configuration: {0}")]
    InvalidConfig(String),
    #[error("extension cell {cell_id} at {physical_start:#010x}..{physical_end:#010x} is not inside a host-confirmed non-executable data range")]
    UnconfirmedDataRange {
        cell_id: u16,
        physical_start: u32,
        physical_end: u32,
    },
    #[error("extension targets executable RDRAM range {physical_start:#010x}..{physical_end:#010x}")]
    ExecutableAddressNotAllowed {
        physical_start: u32,
        physical_end: u32,
    },
    #[error("extension writer span {physical_start:#010x}..{physical_end:#010x} overlaps another writer or M1 rule")]
    OverlappingWriterSpan {
        physical_start: u32,
        physical_end: u32,
    },
    #[error("extension operation refused while an event is executing")]
    ReentrancyNotAllowed,
    #[error("no WASM extension is installed")]
    NotInstalled,
    #[error(transparent)]
    Checkpoint(#[from] ExtensionCheckpointError),
    #[error(transparent)]
    MemoryRule(#[from] MemoryRuleError),
    #[error("{0}")]
    RuntimeFault(ExtensionFaultRecord),
}

/// Validated, pre-checked checkpoint prepared for infallible publication after
/// machine state restore succeeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreparedExtensionRestore {
    checkpoint: ExtensionCheckpoint,
}

impl PreparedExtensionRestore {
    pub fn checkpoint(&self) -> &ExtensionCheckpoint {
        &self.checkpoint
    }
}

struct InstalledExtension {
    config: ExtensionDriverConfig,
    runtime: Box<dyn ExtensionRuntimeAdapter>,
    checkpoint: ExtensionCheckpoint,
}

#[derive(Default)]
struct ExtensionDriverSlot {
    active: Option<InstalledExtension>,
    in_event: bool,
    last_fault: Option<ExtensionFaultRecord>,
}

thread_local! {
    /// Single-branch fast-path gate checked at VI/poll boundaries.
    /// Always `false` when no WASM extension is installed.
    static EXTENSION_ARMED: Cell<bool> = const { Cell::new(false) };
    static EXTENSION_DRIVER: RefCell<ExtensionDriverSlot> = RefCell::new(ExtensionDriverSlot::default());
}

/// Single-branch check for whether a WASM extension is installed on this thread.
#[inline]
pub fn has_installed_extension() -> bool {
    EXTENSION_ARMED.with(Cell::get)
}

/// Canonical `fn64.extension.v1` digest (`E`) of the installed extension, or `None`.
pub fn active_extension_digest() -> Option<[u8; 32]> {
    if !has_installed_extension() {
        return None;
    }
    EXTENSION_DRIVER.with(|cell| {
        cell.borrow()
            .active
            .as_ref()
            .map(|ext| ext.config.extension_digest)
    })
}

/// Check whether an installed extension has any effect writer overlapping `[start, end)`.
pub(crate) fn effect_writers_overlap(start: u32, end: u32) -> bool {
    if !has_installed_extension() || start >= end {
        return false;
    }
    EXTENSION_DRIVER.with(|cell| {
        let Ok(slot) = cell.try_borrow() else {
            return true;
        };
        let Some(ext) = slot.active.as_ref() else {
            return false;
        };
        ext.config.effects.iter().any(|effect| {
            let cell = ext.config.cells[usize::from(effect.cell_id)];
            start < cell.physical_end() && cell.physical_start() < end
        })
    })
}

/// True when an extension event is mid-flight or a prior fault poisoned the extension.
#[cfg(feature = "recomp-rs")]
pub(crate) fn save_blocker_reason() -> Option<&'static str> {
    if !has_installed_extension() {
        return None;
    }
    EXTENSION_DRIVER.with(|cell| {
        let Ok(slot) = cell.try_borrow() else {
            return Some("a WASM extension event is running");
        };
        if slot.in_event {
            return Some("a WASM extension event is running");
        }
        if slot.last_fault.is_some() {
            return Some("the WASM extension faulted");
        }
        None
    })
}

/// Atomically validate and install a capability-scoped extension driver on the
/// simulation thread. Leaves any prior state untouched on error.
pub fn install_extension(
    config: ExtensionDriverConfig,
    runtime: Box<dyn ExtensionRuntimeAdapter>,
) -> Result<(), ExtensionError> {
    if is_netplay_session_active() || crate::si::authoritative_controller_input_installed() {
        return Err(ExtensionError::DisallowedInNetplay);
    }
    config.validate_static()?;
    config.validate_against_live_session()?;

    let checkpoint = ExtensionCheckpoint::initial(config.extension_digest);
    EXTENSION_DRIVER.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.in_event {
            return Err(ExtensionError::ReentrancyNotAllowed);
        }
        if is_netplay_session_active() || crate::si::authoritative_controller_input_installed() {
            return Err(ExtensionError::DisallowedInNetplay);
        }
        slot.active = Some(InstalledExtension {
            config,
            runtime,
            checkpoint,
        });
        slot.last_fault = None;
        EXTENSION_ARMED.with(|flag| flag.set(true));
        Ok(())
    })
}

/// Disarm and drop the installed extension driver, clearing grants and state.
pub fn clear_extension() {
    EXTENSION_ARMED.with(|flag| flag.set(false));
    EXTENSION_DRIVER.with(|cell| {
        let mut slot = cell.borrow_mut();
        slot.active = None;
        slot.in_event = false;
        slot.last_fault = None;
    });
}

/// Reset all extension thread-local state during session teardown.
pub(crate) fn reset_for_session() {
    clear_extension();
}

/// Return the last recorded extension fault, if any.
pub fn last_fault() -> Option<ExtensionFaultRecord> {
    EXTENSION_DRIVER.with(|cell| cell.borrow().last_fault.clone())
}

/// Read the current deterministic [`ExtensionCheckpoint`] when armed.
pub fn current_checkpoint() -> Option<ExtensionCheckpoint> {
    if !has_installed_extension() {
        return None;
    }
    EXTENSION_DRIVER.with(|cell| {
        let slot = cell.borrow();
        if slot.in_event {
            return None;
        }
        slot.active.as_ref().map(|ext| ext.checkpoint)
    })
}

/// Capture the complete 340-byte encoded checkpoint for `simulation_state_digest`
/// ONLY when an extension is armed (returns `None` when unarmed for zero delta).
pub(crate) fn capture_checkpoint_bytes_if_armed() -> Option<[u8; EXTENSION_CHECKPOINT_LEN]> {
    current_checkpoint().map(|cp| cp.encode())
}

/// Validate a checkpoint against the live installed extension config and
/// recheck that all granted cells remain eligible under live confirmed data
/// ranges and non-executable mappings.
pub fn validate_checkpoint_for_live(
    checkpoint: &ExtensionCheckpoint,
) -> Result<(), ExtensionError> {
    let config = EXTENSION_DRIVER.with(|cell| {
        let slot = cell.borrow();
        if slot.in_event {
            return Err(ExtensionError::ReentrancyNotAllowed);
        }
        if let Some(fault) = slot.last_fault.clone() {
            return Err(ExtensionError::RuntimeFault(fault));
        }
        let Some(ext) = slot.active.as_ref() else {
            return Err(ExtensionError::NotInstalled);
        };
        Ok(ext.config.clone())
    })?;
    checkpoint.validate_against(config.extension_digest, config.write_once_mask())?;
    config.validate_against_live_session()?;
    Ok(())
}

/// Prepare and validate a checkpoint restore BEFORE mutating machine state.
pub fn prepare_checkpoint_restore(
    checkpoint: ExtensionCheckpoint,
) -> Result<PreparedExtensionRestore, ExtensionError> {
    validate_checkpoint_for_live(&checkpoint)?;
    Ok(PreparedExtensionRestore { checkpoint })
}

/// Infallibly publish a pre-validated [`PreparedExtensionRestore`] after
/// machine state restore succeeds and before the guest resumes.
#[cfg(feature = "recomp-rs")]
pub(crate) fn publish_prepared_restore(prepared: PreparedExtensionRestore) {
    EXTENSION_DRIVER.with(|cell| {
        let mut slot = cell.borrow_mut();
        let ext = slot
            .active
            .as_mut()
            .expect("prepared extension restore requires an installed extension");
        debug_assert_eq!(ext.config.extension_digest, prepared.checkpoint.extension_digest);
        ext.checkpoint = prepared.checkpoint;
        slot.last_fault = None;
    });
}

/// Take the active extension out of TLS while marking `in_event = true`,
/// returning an RAII guard that puts it back even on unwind.
struct EventCheckout {
    ext: Option<InstalledExtension>,
}

impl EventCheckout {
    fn take() -> Result<Option<Self>, ExtensionError> {
        EXTENSION_DRIVER.with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.in_event {
                return Err(ExtensionError::ReentrancyNotAllowed);
            }
            // Terminal fault latch: once any event faults, refuse all
            // subsequent events fail-closed until session teardown/reinstall.
            if let Some(fault) = slot.last_fault.clone() {
                return Err(ExtensionError::RuntimeFault(fault));
            }
            let Some(ext) = slot.active.take() else {
                return Ok(None);
            };
            slot.in_event = true;
            Ok(Some(Self { ext: Some(ext) }))
        })
    }

    fn ext_mut(&mut self) -> &mut InstalledExtension {
        self.ext.as_mut().expect("checked-out extension is present")
    }
}

impl Drop for EventCheckout {
    fn drop(&mut self) {
        let ext = self.ext.take();
        let _ = EXTENSION_DRIVER.try_with(|cell| {
            if let Ok(mut slot) = cell.try_borrow_mut() {
                slot.active = ext;
                slot.in_event = false;
            }
        });
    }
}

fn record_fault(fault: &ExtensionFaultRecord) {
    EXTENSION_DRIVER.with(|cell| {
        cell.borrow_mut().last_fault = Some(fault.clone());
    });
}

/// Execute one committed controller poll boundary on the armed extension.
/// Poll events may update private state only; any effect emission is rejected.
pub fn try_execute_on_poll_boundary(
    at: Cycles,
    pads: [u64; 4],
) -> Result<(), ExtensionError> {
    if !has_installed_extension() {
        return Ok(());
    }
    let Some(mut checkout) = EventCheckout::take()? else {
        return Ok(());
    };
    let ext = checkout.ext_mut();
    if !ext.config.allow_poll {
        return Ok(());
    }

    let module_prefix = ext.config.module_prefix();
    let Some(next_ordinal) = ext
        .checkpoint
        .poll_ordinal
        .checked_add(1)
        .filter(|&o| i64::try_from(o).is_ok())
    else {
        let fault = ExtensionFaultRecord {
            module_prefix,
            kind: ExtensionEventKind::Poll,
            ordinal: ext.checkpoint.poll_ordinal,
            fault_code: "ordinal-overflow",
            detail: "poll ordinal overflowed i64::MAX".into(),
        };
        drop(checkout);
        record_fault(&fault);
        return Err(ExtensionError::RuntimeFault(fault));
    };

    let next_polls_since_vi = ext.checkpoint.polls_since_vi.checked_add(1);
    if next_polls_since_vi.is_none_or(|n| n > MAX_POLLS_PER_VI) {
        let fault = ExtensionFaultRecord {
            module_prefix,
            kind: ExtensionEventKind::Poll,
            ordinal: next_ordinal,
            fault_code: "poll-burst-limit",
            detail: format!(
                "committed polls since last VI exceeded limit {MAX_POLLS_PER_VI}"
            ),
        };
        drop(checkout);
        record_fault(&fault);
        return Err(ExtensionError::RuntimeFault(fault));
    }
    let next_polls_since_vi = next_polls_since_vi.unwrap();

    let input = ExtensionEventInput {
        kind: ExtensionEventKind::Poll,
        ordinal: next_ordinal,
        cycles: at.get(),
        cells: &[],
        pads,
        state: ext.checkpoint.state_words,
        fired_effects_mask: ext.checkpoint.fired_effect_mask,
    };

    let output = match ext.runtime.on_event(&input) {
        Ok(out) => out,
        Err(err) => {
            let fault = ExtensionFaultRecord {
                module_prefix,
                kind: ExtensionEventKind::Poll,
                ordinal: next_ordinal,
                fault_code: err.fault_code,
                detail: err.detail,
            };
            drop(checkout);
            record_fault(&fault);
            return Err(ExtensionError::RuntimeFault(fault));
        }
    };

    if output.emitted_effect.is_some() {
        let fault = ExtensionFaultRecord {
            module_prefix,
            kind: ExtensionEventKind::Poll,
            ordinal: next_ordinal,
            fault_code: "unauthorized-poll-effect",
            detail: "poll event attempted to emit a memory write effect".into(),
        };
        drop(checkout);
        record_fault(&fault);
        return Err(ExtensionError::RuntimeFault(fault));
    }

    let next_digest = chain_event_digest(
        ext.checkpoint.event_digest,
        ExtensionEventKind::Poll,
        next_ordinal,
        at.get(),
        EventDigestPayload::PollPads(pads),
        None,
        &output.next_state,
    );

    // Infallible publication of committed poll state.
    ext.checkpoint.poll_ordinal = next_ordinal;
    ext.checkpoint.polls_since_vi = next_polls_since_vi;
    ext.checkpoint.event_digest = next_digest;
    ext.checkpoint.state_words = output.next_state;
    Ok(())
}

/// Execute one committed VI boundary on the armed extension, strictly after
/// VI presentation and M1 memory rules.
pub fn try_execute_on_vi_boundary(
    retrace_at: EmulatedInstant,
) -> Result<(), ExtensionError> {
    if !has_installed_extension() {
        return Ok(());
    }
    let Some(mut checkout) = EventCheckout::take()? else {
        return Ok(());
    };
    let ext = checkout.ext_mut();
    if !ext.config.allow_vi {
        // Poll-only extension: reset per-VI poll burst counter at VI boundary.
        ext.checkpoint.polls_since_vi = 0;
        return Ok(());
    }

    let module_prefix = ext.config.module_prefix();
    let Some(next_ordinal) = ext
        .checkpoint
        .vi_ordinal
        .checked_add(1)
        .filter(|&o| i64::try_from(o).is_ok())
    else {
        let fault = ExtensionFaultRecord {
            module_prefix,
            kind: ExtensionEventKind::Vi,
            ordinal: ext.checkpoint.vi_ordinal,
            fault_code: "ordinal-overflow",
            detail: "VI ordinal overflowed i64::MAX".into(),
        };
        drop(checkout);
        record_fault(&fault);
        return Err(ExtensionError::RuntimeFault(fault));
    };

    // Revalidate every granted cell against host-confirmed data ranges and
    // live executable mappings before reading RDRAM.
    let mut cell_values = Vec::with_capacity(ext.config.cells.len());
    for &cell in &ext.config.cells {
        let start = cell.physical_start();
        let end = cell.physical_end();
        if !ext.config.covers_cell(cell) {
            let fault = ExtensionFaultRecord {
                module_prefix,
                kind: ExtensionEventKind::Vi,
                ordinal: next_ordinal,
                fault_code: "unconfirmed-data-range",
                detail: format!(
                    "cell {} at {start:#010x}..{end:#010x} lacks host-confirmed data range",
                    cell.id
                ),
            };
            drop(checkout);
            record_fault(&fault);
            return Err(ExtensionError::RuntimeFault(fault));
        }
        if is_executable_physical_range(start, end) {
            let fault = ExtensionFaultRecord {
                module_prefix,
                kind: ExtensionEventKind::Vi,
                ordinal: next_ordinal,
                fault_code: "executable-range-collision",
                detail: format!(
                    "cell {} at {start:#010x}..{end:#010x} intersects executable RDRAM",
                    cell.id
                ),
            };
            drop(checkout);
            record_fault(&fault);
            return Err(ExtensionError::RuntimeFault(fault));
        }
        let val = match snapshot_coherent_rdram(cell.address, cell.width) {
            Ok(v) => v,
            Err(err) => {
                let fault = ExtensionFaultRecord {
                    module_prefix,
                    kind: ExtensionEventKind::Vi,
                    ordinal: next_ordinal,
                    fault_code: "coherent-read-failed",
                    detail: err.to_string(),
                };
                drop(checkout);
                record_fault(&fault);
                return Err(ExtensionError::RuntimeFault(fault));
            }
        };
        cell_values.push(val);
    }

    let input = ExtensionEventInput {
        kind: ExtensionEventKind::Vi,
        ordinal: next_ordinal,
        cycles: retrace_at.get(),
        cells: &cell_values,
        pads: [0; 4],
        state: ext.checkpoint.state_words,
        fired_effects_mask: ext.checkpoint.fired_effect_mask,
    };

    let output = match ext.runtime.on_event(&input) {
        Ok(out) => out,
        Err(err) => {
            let fault = ExtensionFaultRecord {
                module_prefix,
                kind: ExtensionEventKind::Vi,
                ordinal: next_ordinal,
                fault_code: err.fault_code,
                detail: err.detail,
            };
            drop(checkout);
            record_fault(&fault);
            return Err(ExtensionError::RuntimeFault(fault));
        }
    };

    // Complete ALL fallible validation and reserve next state BEFORE the store.
    let mut next_fired_mask = ext.checkpoint.fired_effect_mask;
    let validated_write = if let Some(emitted) = output.emitted_effect {
        if !ext.config.allow_effect_write {
            let fault = ExtensionFaultRecord {
                module_prefix,
                kind: ExtensionEventKind::Vi,
                ordinal: next_ordinal,
                fault_code: "unauthorized-effect-write",
                detail: "emit attempted without effect.write grant".into(),
            };
            drop(checkout);
            record_fault(&fault);
            return Err(ExtensionError::RuntimeFault(fault));
        }
        let Some(&effect) = ext.config.effects.get(usize::from(emitted.effect_id)) else {
            let fault = ExtensionFaultRecord {
                module_prefix,
                kind: ExtensionEventKind::Vi,
                ordinal: next_ordinal,
                fault_code: "invalid-effect-id",
                detail: format!("effect ID {} out of bounds", emitted.effect_id),
            };
            drop(checkout);
            record_fault(&fault);
            return Err(ExtensionError::RuntimeFault(fault));
        };
        let cell = ext.config.cells[usize::from(effect.cell_id)];
        if emitted.value > cell.width.max_value() {
            let fault = ExtensionFaultRecord {
                module_prefix,
                kind: ExtensionEventKind::Vi,
                ordinal: next_ordinal,
                fault_code: "effect-value-out-of-range",
                detail: format!(
                    "effect {} value {:#x} exceeds width {:?}",
                    effect.id, emitted.value, cell.width
                ),
            };
            drop(checkout);
            record_fault(&fault);
            return Err(ExtensionError::RuntimeFault(fault));
        }
        if effect.action == ExtensionEffectAction::WriteOnce {
            let bit = 1u16 << effect.id;
            if (next_fired_mask & bit) != 0 {
                let fault = ExtensionFaultRecord {
                    module_prefix,
                    kind: ExtensionEventKind::Vi,
                    ordinal: next_ordinal,
                    fault_code: "write-once-already-fired",
                    detail: format!("write-once effect {} already fired", effect.id),
                };
                drop(checkout);
                record_fault(&fault);
                return Err(ExtensionError::RuntimeFault(fault));
            }
            next_fired_mask |= bit;
        }
        let start = cell.physical_start();
        let end = cell.physical_end();
        if !ext.config.covers_cell(cell) {
            let fault = ExtensionFaultRecord {
                module_prefix,
                kind: ExtensionEventKind::Vi,
                ordinal: next_ordinal,
                fault_code: "unconfirmed-data-range",
                detail: format!(
                    "effect {} target {start:#010x}..{end:#010x} lacks host-confirmed data range",
                    effect.id
                ),
            };
            drop(checkout);
            record_fault(&fault);
            return Err(ExtensionError::RuntimeFault(fault));
        }
        if is_executable_physical_range(start, end) {
            let fault = ExtensionFaultRecord {
                module_prefix,
                kind: ExtensionEventKind::Vi,
                ordinal: next_ordinal,
                fault_code: "executable-range-collision",
                detail: format!(
                    "effect {} target {start:#010x}..{end:#010x} intersects executable RDRAM",
                    effect.id
                ),
            };
            drop(checkout);
            record_fault(&fault);
            return Err(ExtensionError::RuntimeFault(fault));
        }
        if writer_spans_overlap_m1(start, end) {
            let fault = ExtensionFaultRecord {
                module_prefix,
                kind: ExtensionEventKind::Vi,
                ordinal: next_ordinal,
                fault_code: "writer-span-overlap",
                detail: format!(
                    "effect {} target {start:#010x}..{end:#010x} overlaps an M1 rule writer",
                    effect.id
                ),
            };
            drop(checkout);
            record_fault(&fault);
            return Err(ExtensionError::RuntimeFault(fault));
        }
        Some((effect.id, cell, emitted.value))
    } else {
        None
    };

    let next_digest = chain_event_digest(
        ext.checkpoint.event_digest,
        ExtensionEventKind::Vi,
        next_ordinal,
        retrace_at.get(),
        EventDigestPayload::ViCells(&cell_values),
        output.emitted_effect,
        &output.next_state,
    );

    if let Some((effect_id, cell, value)) = validated_write {
        let owner_id = format!("wasm-ext/{module_prefix}/effect-{effect_id}");
        if let Err(err) =
            commit_single_coherent_rdram_write(&owner_id, cell.address, cell.width, value)
        {
            let fault = ExtensionFaultRecord {
                module_prefix,
                kind: ExtensionEventKind::Vi,
                ordinal: next_ordinal,
                fault_code: "coherent-write-failed",
                detail: err.to_string(),
            };
            drop(checkout);
            record_fault(&fault);
            return Err(ExtensionError::RuntimeFault(fault));
        }
    }

    // Infallibly publish private state, counters, digest, and one-shot bit
    // strictly after successful write (or successful read-only return).
    ext.checkpoint.vi_ordinal = next_ordinal;
    ext.checkpoint.polls_since_vi = 0;
    ext.checkpoint.event_digest = next_digest;
    ext.checkpoint.fired_effect_mask = next_fired_mask;
    ext.checkpoint.state_words = output.next_state;
    Ok(())
}

/// Internal poll-boundary hook invoked by `pi::timing::advance_device_time_step_inner`.
/// Stops the current session loudly on fault so guest code never resumes with a
/// silently disabled extension.
#[inline]
pub(crate) fn execute_on_poll_boundary(at: Cycles, pads: [u64; 4]) {
    if !has_installed_extension() {
        return;
    }
    if let Err(error) = try_execute_on_poll_boundary(at, pads) {
        crate::guest_crash::record_session_fault("extension::poll", error.to_string());
        panic!("fn64 WASM extension failed at poll boundary {at:?}: {error}");
    }
}

/// Internal VI-boundary hook invoked by `pi::timing::advance_device_time_step_inner`
/// strictly after VI presentation and M1 memory rules.
#[inline]
pub(crate) fn execute_on_vi_boundary(retrace_at: EmulatedInstant) {
    if !has_installed_extension() {
        return;
    }
    if let Err(error) = try_execute_on_vi_boundary(retrace_at) {
        crate::guest_crash::record_session_fault("extension::vi", error.to_string());
        panic!("fn64 WASM extension failed at VI boundary {retrace_at:?}: {error}");
    }
}

fn encode_hex_prefix_12(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(12);
    for &b in &bytes[..6] {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}
