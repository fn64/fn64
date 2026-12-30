//! Clean-room user memory rule IR, deterministic VI-boundary execution engine,
//! and documented GameShark / Action Replay dialect importer.
//!
//! # Architecture & Clean-Room Guarantees
//!
//! - **Zero per-game code, zero bundled cheat databases:** rules are supplied
//!   purely as external user data validated into this typed IR before activation.
//! - **Single execution owner:** active rules execute strictly on the simulation
//!   thread at committed VI retrace boundaries ([`MemoryRuleEvent::OnViBoundary`])
//!   in deterministic `sequence_number` order — never as an unconditional
//!   per-instruction callback.
//! - **Data-only RDRAM & coherence:** addresses are bounded to physical/KSEG0/
//!   KSEG1 RDRAM, width-aligned, and rejected loudly if they target MMIO,
//!   cartridge ROM/PI/PIF space, out-of-range RDRAM, or live executable code
//!   ranges. Reads and writes synchronize/invalidate GPU-resident ranges and
//!   route mutations through the attributed [`WriterChannel::HostAbi`] host-memory
//!   path when the recompiler runtime is active.
//! - **Zero delta when inactive or disabled:** when no simulation-mutating rules
//!   are active, [`active_simulation_rules_digest`] returns `None`, the VI hook
//!   takes a single thread-local boolean fast path, zero guest bytes are written,
//!   and execution / save-state headers / flight records / state digests are
//!   bit-identical to a rule-free run.

pub mod gameshark;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};

use fn64_runtime::rdram::DEFAULT_RDRAM_SIZE;
use fn64_runtime::{EmulatedInstant, RdramAddr};
use sha2::{Digest, Sha256};

use crate::with_host;

pub use gameshark::parse_gameshark_rules;

/// Version of the typed memory rule IR schema.
pub const MEMORY_RULE_IR_VERSION: u32 = 1;

/// Maximum number of rules accepted in a single [`MemoryRuleGroup`].
pub const MAX_RULES_PER_GROUP: usize = 4096;

/// Maximum nesting depth of [`MemoryRulePredicate::All`].
pub const MAX_PREDICATE_DEPTH: usize = 16;

/// Maximum number of leaf comparisons permitted inside one rule's predicate.
pub const MAX_PREDICATE_LEAVES: usize = 64;

/// Domain separation prefix for canonical simulation rule-group SHA-256 digests.
const MEMORY_RULE_MANIFEST_DOMAIN: &[u8] = b"fn64.memory-rules.manifest.v1\0";

/// Start of RCP / RDRAM-chip MMIO physical space (`0x03F0_0000..0x0500_0000`).
const MMIO_PHYSICAL_START: u32 = 0x03F0_0000;
/// Exclusive end of RCP MMIO physical space (RDRAM regs, SP, DP, MI, VI, AI, PI, RI, SI).
const MMIO_PHYSICAL_END: u32 = 0x0500_0000;
/// Exclusive end of direct-mapped KSEG0/KSEG1 512 MiB physical window (PI domains, ROM, PIF).
const DIRECT_PHYSICAL_END: u32 = 0x2000_0000;

const KSEG0_BASE: u32 = 0x8000_0000;
const KSEG0_END: u32 = 0xA000_0000;
const KSEG1_BASE: u32 = 0xA000_0000;
const KSEG1_END: u32 = 0xC000_0000;

/// Typed error returned when parsing, validating, installing, or executing
/// memory rules. All validation failures fail closed before activating any rule.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MemoryRuleError {
    #[error(
        "unsupported memory rule IR version {found} (expected {MEMORY_RULE_IR_VERSION})"
    )]
    UnsupportedIrVersion { found: u32 },
    #[error("memory rule group_id must not be empty")]
    EmptyGroupId,
    #[error("memory rule at sequence {sequence_number} has an empty rule_id")]
    EmptyRuleId { sequence_number: u64 },
    #[error("duplicate memory rule_id `{rule_id}` in rule group")]
    DuplicateRuleId { rule_id: String },
    #[error("duplicate memory rule sequence_number {sequence_number} in rule group")]
    DuplicateSequenceNumber { sequence_number: u64 },
    #[error("memory rule group contains {count} rules, exceeding limit {MAX_RULES_PER_GROUP}")]
    TooManyRules { count: usize },
    #[error("memory rule `{rule_id}` predicate nesting exceeds depth limit {MAX_PREDICATE_DEPTH}")]
    PredicateDepthExceeded { rule_id: String },
    #[error("memory rule `{rule_id}` predicate contains more than {MAX_PREDICATE_LEAVES} comparisons")]
    PredicateTooLarge { rule_id: String },
    #[error(
        "memory rule targets MMIO register address {raw_address:#010x}; only data-only RDRAM is permitted"
    )]
    MmioAddressNotAllowed { raw_address: u32 },
    #[error(
        "memory rule targets non-RDRAM cartridge/device address {raw_address:#010x}; only data-only RDRAM is permitted"
    )]
    NonRdramAddress { raw_address: u32 },
    #[error(
        "memory rule address {raw_address:#010x} (width {width:?}) is outside bounded RDRAM ({rdram_len:#x} bytes)"
    )]
    AddressOutOfRdramRange {
        raw_address: u32,
        width: MemoryRuleWidth,
        rdram_len: usize,
    },
    #[error("memory rule address {raw_address:#010x} is misaligned for width {width:?}")]
    MisalignedAddress {
        raw_address: u32,
        width: MemoryRuleWidth,
    },
    #[error("memory rule value {value:#06x} exceeds maximum {max:#06x} for width {width:?}")]
    ValueOutOfRangeForWidth {
        value: u16,
        width: MemoryRuleWidth,
        max: u16,
    },
    #[error(
        "memory rule `{rule_id}` targets executable RDRAM range {physical_start:#010x}..{physical_end:#010x}; mutating rules are strictly data-only"
    )]
    ExecutableAddressNotAllowed {
        rule_id: String,
        physical_start: u32,
        physical_end: u32,
    },
    #[error(
        "line {line}: unsupported GameShark/Action Replay opcode 0x{opcode:02X} (raw word {raw_address:#010x}). For code patches use a .bps or .ips soft patch"
    )]
    UnsupportedOpcode {
        line: usize,
        opcode: u8,
        raw_address: u32,
    },
    #[error("line {line}: malformed GameShark/Action Replay code line ({detail})")]
    MalformedCodeLine { line: usize, detail: String },
    #[error(
        "line {line}: conditional activator has no following action code line in the group"
    )]
    DanglingActivator { line: usize },
    #[error("unknown memory rule_id `{rule_id}`")]
    UnknownRuleId { rule_id: String },
    #[error("GS button codes (88/89) cannot be synced online")]
    LocalButtonInNetplay,
    #[error("Host cheats do not match the agreed simulation rules digest")]
    SyncedDigestMismatch,
    #[error("Local memory rules cannot be activated during netplay")]
    DisallowedInNetplay,
    #[error("memory rules cannot execute because no guest RDRAM is registered")]
    NoRegisteredRdram,
    #[error("coherent host memory write failed at physical RDRAM {physical:#010x} (width {width:?})")]
    WriteFailed {
        physical: u32,
        width: MemoryRuleWidth,
    },
}

/// Deterministic guest boundary at which a memory rule executes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MemoryRuleEvent {
    /// Execute between guest steps on the simulation thread at each committed
    /// VI retrace boundary.
    OnViBoundary,
}

impl MemoryRuleEvent {
    const fn canonical_tag(self) -> u8 {
        match self {
            Self::OnViBoundary => 1,
        }
    }
}

/// Access width in N64 big-endian guest byte order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MemoryRuleWidth {
    U8,
    U16,
}

impl MemoryRuleWidth {
    pub const fn byte_len(self) -> u32 {
        match self {
            Self::U8 => 1,
            Self::U16 => 2,
        }
    }

    pub const fn alignment(self) -> u32 {
        self.byte_len()
    }

    pub const fn max_value(self) -> u16 {
        match self {
            Self::U8 => 0x00FF,
            Self::U16 => 0xFFFF,
        }
    }

    const fn canonical_tag(self) -> u8 {
        match self {
            Self::U8 => 1,
            Self::U16 => 2,
        }
    }

    pub const fn validate_value(self, value: u16) -> Result<u16, MemoryRuleError> {
        let max = self.max_value();
        if value > max {
            Err(MemoryRuleError::ValueOutOfRangeForWidth {
                value,
                width: self,
                max,
            })
        } else {
            Ok(value)
        }
    }
}

/// A validated physical RDRAM byte offset guaranteed to lie inside bounded
/// data-only RDRAM (`< DEFAULT_RDRAM_SIZE`) and to satisfy width alignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RdramRuleAddress {
    physical: u32,
}

impl RdramRuleAddress {
    /// Parse and validate a physical, KSEG0 (`0x8000_0000..0x8080_0000`), or
    /// KSEG1 (`0xA000_0000..0xA080_0000`) RDRAM address against the standard
    /// 8 MiB N64 RDRAM extent.
    pub fn parse(raw_address: u32, width: MemoryRuleWidth) -> Result<Self, MemoryRuleError> {
        Self::parse_within(raw_address, width, DEFAULT_RDRAM_SIZE)
    }

    /// Parse and validate a physical, KSEG0, or KSEG1 RDRAM address against an
    /// explicit RDRAM byte capacity `rdram_len` (clamped at `DEFAULT_RDRAM_SIZE`).
    pub fn parse_within(
        raw_address: u32,
        width: MemoryRuleWidth,
        rdram_len: usize,
    ) -> Result<Self, MemoryRuleError> {
        let bounded_len = rdram_len.min(DEFAULT_RDRAM_SIZE);
        let direct_physical = if raw_address < DIRECT_PHYSICAL_END {
            Some(raw_address)
        } else if (KSEG0_BASE..KSEG0_END).contains(&raw_address) {
            Some(raw_address - KSEG0_BASE)
        } else if (KSEG1_BASE..KSEG1_END).contains(&raw_address) {
            Some(raw_address - KSEG1_BASE)
        } else {
            None
        };

        let Some(physical) = direct_physical else {
            return Err(MemoryRuleError::AddressOutOfRdramRange {
                raw_address,
                width,
                rdram_len: bounded_len,
            });
        };

        if (MMIO_PHYSICAL_START..MMIO_PHYSICAL_END).contains(&physical) {
            return Err(MemoryRuleError::MmioAddressNotAllowed { raw_address });
        }
        if physical >= MMIO_PHYSICAL_END {
            return Err(MemoryRuleError::NonRdramAddress { raw_address });
        }

        let end = physical.checked_add(width.byte_len()).ok_or(
            MemoryRuleError::AddressOutOfRdramRange {
                raw_address,
                width,
                rdram_len: bounded_len,
            },
        )?;
        if end as usize > bounded_len {
            return Err(MemoryRuleError::AddressOutOfRdramRange {
                raw_address,
                width,
                rdram_len: bounded_len,
            });
        }
        if !physical.is_multiple_of(width.alignment()) {
            return Err(MemoryRuleError::MisalignedAddress { raw_address, width });
        }

        Ok(Self { physical })
    }

    /// Re-validate this address against a specific `width` and `rdram_len`.
    pub fn validate_for(
        self,
        width: MemoryRuleWidth,
        rdram_len: usize,
    ) -> Result<(), MemoryRuleError> {
        Self::parse_within(self.kseg0(), width, rdram_len).map(|_| ())
    }

    pub const fn physical(self) -> u32 {
        self.physical
    }

    pub const fn kseg0(self) -> u32 {
        KSEG0_BASE | self.physical
    }

    pub const fn end_physical(self, width: MemoryRuleWidth) -> u32 {
        self.physical + width.byte_len()
    }

    pub const fn to_rdram_addr(self) -> RdramAddr {
        RdramAddr::from_offset(self.physical)
    }
}

/// Deterministic RDRAM comparison predicate evaluated at [`MemoryRuleEvent::OnViBoundary`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryRulePredicate {
    Always,
    /// Offline host input sampled once per VI boundary.
    GsButton,
    Eq {
        address: RdramRuleAddress,
        width: MemoryRuleWidth,
        value: u16,
    },
    Ne {
        address: RdramRuleAddress,
        width: MemoryRuleWidth,
        value: u16,
    },
    /// Conjunction of sub-predicates (used e.g. for chained GameShark
    /// `D0`/`D1`/`D2`/`D3` activators). An empty `All` behaves like `Always`.
    All(Vec<MemoryRulePredicate>),
}

impl MemoryRulePredicate {
    /// Construct a validated `Eq` predicate.
    pub fn eq(
        raw_address: u32,
        width: MemoryRuleWidth,
        value: u16,
    ) -> Result<Self, MemoryRuleError> {
        let address = RdramRuleAddress::parse(raw_address, width)?;
        let value = width.validate_value(value)?;
        Ok(Self::Eq {
            address,
            width,
            value,
        })
    }

    /// Construct a validated `Ne` predicate.
    pub fn ne(
        raw_address: u32,
        width: MemoryRuleWidth,
        value: u16,
    ) -> Result<Self, MemoryRuleError> {
        let address = RdramRuleAddress::parse(raw_address, width)?;
        let value = width.validate_value(value)?;
        Ok(Self::Ne {
            address,
            width,
            value,
        })
    }

    fn validate(
        &self,
        rule_id: &str,
        rdram_len: usize,
        depth: usize,
        leaves: &mut usize,
    ) -> Result<(), MemoryRuleError> {
        if depth > MAX_PREDICATE_DEPTH {
            return Err(MemoryRuleError::PredicateDepthExceeded {
                rule_id: rule_id.to_owned(),
            });
        }
        if !matches!(self, Self::Always | Self::All(_)) {
            *leaves += 1;
            if *leaves > MAX_PREDICATE_LEAVES {
                return Err(MemoryRuleError::PredicateTooLarge {
                    rule_id: rule_id.to_owned(),
                });
            }
        }
        match self {
            Self::Always | Self::GsButton => Ok(()),
            Self::Eq {
                address,
                width,
                value,
            }
            | Self::Ne {
                address,
                width,
                value,
            } => {
                address.validate_for(*width, rdram_len)?;
                width.validate_value(*value)?;
                Ok(())
            }
            Self::All(items) => {
                for item in items {
                    item.validate(rule_id, rdram_len, depth + 1, leaves)?;
                }
                Ok(())
            }
        }
    }

    /// Canonicalize nested `All` / `Always` nodes into a flat canonical form so
    /// semantically equivalent predicates hash identically.
    fn canonicalize(self) -> Self {
        fn flatten(pred: MemoryRulePredicate, out: &mut Vec<MemoryRulePredicate>) {
            match pred {
                MemoryRulePredicate::Always => {}
                MemoryRulePredicate::All(items) => {
                    for item in items {
                        flatten(item, out);
                    }
                }
                leaf => out.push(leaf),
            }
        }
        let mut flat = Vec::new();
        flatten(self, &mut flat);
        match flat.len() {
            0 => Self::Always,
            1 => flat.pop().unwrap(),
            _ => Self::All(flat),
        }
    }

    fn encode_canonical(&self, hasher: &mut Sha256) {
        match self {
            Self::Always => hasher.update([0u8]),
            Self::GsButton => hasher.update([4u8]),
            Self::Eq {
                address,
                width,
                value,
            } => {
                hasher.update([1u8]);
                hasher.update(address.physical().to_le_bytes());
                hasher.update([width.canonical_tag()]);
                hasher.update(value.to_le_bytes());
            }
            Self::Ne {
                address,
                width,
                value,
            } => {
                hasher.update([2u8]);
                hasher.update(address.physical().to_le_bytes());
                hasher.update([width.canonical_tag()]);
                hasher.update(value.to_le_bytes());
            }
            Self::All(items) => {
                hasher.update([3u8]);
                let len = u32::try_from(items.len()).expect("validated predicate count fits u32");
                hasher.update(len.to_le_bytes());
                for item in items {
                    item.encode_canonical(hasher);
                }
            }
        }
    }
}

/// Effect performed when a rule's predicate matches at [`MemoryRuleEvent::OnViBoundary`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MemoryRuleAction {
    /// Read-only observe: records the current value without mutating RDRAM.
    Watch,
    /// Write `value` once on the first matching VI boundary while enabled.
    WriteOnce { value: u16 },
    /// Write `value` on every matching VI boundary while enabled.
    Freeze { value: u16 },
}

impl MemoryRuleAction {
    /// True for actions that can write guest memory and thus affect simulation.
    pub const fn mutates_simulation(self) -> bool {
        match self {
            Self::Watch => false,
            Self::WriteOnce { .. } | Self::Freeze { .. } => true,
        }
    }

    pub const fn write_value(self) -> Option<u16> {
        match self {
            Self::Watch => None,
            Self::WriteOnce { value } | Self::Freeze { value } => Some(value),
        }
    }

    const fn canonical_tag(self) -> u8 {
        match self {
            Self::Watch => 0,
            Self::WriteOnce { .. } => 1,
            Self::Freeze { .. } => 2,
        }
    }

    fn encode_canonical(self, hasher: &mut Sha256) {
        hasher.update([self.canonical_tag()]);
        if let Some(value) = self.write_value() {
            hasher.update(value.to_le_bytes());
        }
    }
}

/// One typed, deterministic memory rule in the versioned IR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryRule {
    pub rule_id: String,
    pub label: String,
    pub enabled: bool,
    pub sequence_number: u64,
    pub event: MemoryRuleEvent,
    pub address: RdramRuleAddress,
    pub width: MemoryRuleWidth,
    pub predicate: MemoryRulePredicate,
    pub action: MemoryRuleAction,
}

impl MemoryRule {
    fn validate(&self, rdram_len: usize) -> Result<(), MemoryRuleError> {
        if self.rule_id.trim().is_empty() {
            return Err(MemoryRuleError::EmptyRuleId {
                sequence_number: self.sequence_number,
            });
        }
        self.address.validate_for(self.width, rdram_len)?;
        if let Some(value) = self.action.write_value() {
            self.width.validate_value(value)?;
        }
        let mut leaves = 0usize;
        self.predicate
            .validate(&self.rule_id, rdram_len, 0, &mut leaves)?;
        Ok(())
    }

    pub const fn is_active_simulation_rule(&self) -> bool {
        self.enabled && self.action.mutates_simulation()
    }
}

/// A validated, versioned, deterministically ordered set of memory rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryRuleGroup {
    version: u32,
    group_id: String,
    label: String,
    rules: Vec<MemoryRule>,
}

impl MemoryRuleGroup {
    /// Validate EVERY rule in `rules` before constructing the group.
    /// Rules are canonically ordered by `sequence_number`.
    pub fn new(
        group_id: impl Into<String>,
        label: impl Into<String>,
        rules: Vec<MemoryRule>,
    ) -> Result<Self, MemoryRuleError> {
        Self::with_version(MEMORY_RULE_IR_VERSION, group_id, label, rules)
    }

    /// Construct with an explicit schema version, rejecting unknown versions loudly.
    pub fn with_version(
        version: u32,
        group_id: impl Into<String>,
        label: impl Into<String>,
        mut rules: Vec<MemoryRule>,
    ) -> Result<Self, MemoryRuleError> {
        if version != MEMORY_RULE_IR_VERSION {
            fn64_runtime::record_unsupported_event(
                fn64_runtime::UnsupportedSubsystem::Abi,
                "abi.memory-rules.unsupported-ir-version",
                format!(
                    "memory rule IR version {version} is unsupported; expected {MEMORY_RULE_IR_VERSION}"
                ),
                None,
                fn64_runtime::UnsupportedDisposition::ReturnedError,
            );
            return Err(MemoryRuleError::UnsupportedIrVersion { found: version });
        }
        let group_id = group_id.into();
        if group_id.trim().is_empty() {
            return Err(MemoryRuleError::EmptyGroupId);
        }
        if rules.len() > MAX_RULES_PER_GROUP {
            return Err(MemoryRuleError::TooManyRules { count: rules.len() });
        }
        let mut seen_ids = BTreeSet::new();
        let mut seen_sequences = BTreeSet::new();
        for rule in &mut rules {
            rule.validate(DEFAULT_RDRAM_SIZE)?;
            if !seen_ids.insert(rule.rule_id.clone()) {
                return Err(MemoryRuleError::DuplicateRuleId {
                    rule_id: rule.rule_id.clone(),
                });
            }
            if !seen_sequences.insert(rule.sequence_number) {
                return Err(MemoryRuleError::DuplicateSequenceNumber {
                    sequence_number: rule.sequence_number,
                });
            }
            let pred = std::mem::replace(&mut rule.predicate, MemoryRulePredicate::Always);
            rule.predicate = pred.canonicalize();
        }
        rules.sort_by_key(|rule| rule.sequence_number);
        Ok(Self {
            version,
            group_id,
            label: label.into(),
            rules,
        })
    }

    pub const fn version(&self) -> u32 {
        self.version
    }

    pub fn group_id(&self) -> &str {
        &self.group_id
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn rules(&self) -> &[MemoryRule] {
        &self.rules
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    pub fn has_any_enabled_rules(&self) -> bool {
        self.rules.iter().any(|rule| rule.enabled)
    }

    pub fn has_active_simulation_rules(&self) -> bool {
        self.rules.iter().any(MemoryRule::is_active_simulation_rule)
    }

    pub fn set_rule_enabled(
        &mut self,
        rule_id: &str,
        enabled: bool,
    ) -> Result<bool, MemoryRuleError> {
        let Some(rule) = self.rules.iter_mut().find(|r| r.rule_id == rule_id) else {
            return Err(MemoryRuleError::UnknownRuleId {
                rule_id: rule_id.to_owned(),
            });
        };
        let previous = rule.enabled;
        rule.enabled = enabled;
        Ok(previous)
    }

    pub fn set_all_enabled(&mut self, enabled: bool) {
        for rule in &mut self.rules {
            rule.enabled = enabled;
        }
    }

    /// Re-validate every rule against a concrete live RDRAM length.
    pub fn validate_against_rdram_len(&self, rdram_len: usize) -> Result<(), MemoryRuleError> {
        for rule in &self.rules {
            rule.validate(rdram_len)?;
        }
        Ok(())
    }

    /// Canonical SHA-256 over the active simulation-mutating rules in strict
    /// `sequence_number` order.
    ///
    /// Returns `None` when no simulation-mutating rule is enabled (either empty,
    /// all disabled, or watch-only), guaranteeing **zero delta** on rule-free
    /// runs, save-state headers, and flight records.
    pub fn active_simulation_rules_digest(&self) -> Option<[u8; 32]> {
        let active: Vec<&MemoryRule> = self
            .rules
            .iter()
            .filter(|rule| rule.is_active_simulation_rule())
            .collect();
        if active.is_empty() {
            return None;
        }
        let mut hasher = Sha256::new();
        hasher.update(MEMORY_RULE_MANIFEST_DOMAIN);
        hasher.update(self.version.to_le_bytes());
        let count = u32::try_from(active.len()).expect("validated rule count fits u32");
        hasher.update(count.to_le_bytes());
        for rule in active {
            hasher.update(rule.sequence_number.to_le_bytes());
            hasher.update([rule.event.canonical_tag()]);
            hasher.update(rule.address.physical().to_le_bytes());
            hasher.update([rule.width.canonical_tag()]);
            rule.predicate.encode_canonical(&mut hasher);
            rule.action.encode_canonical(&mut hasher);
        }
        let digest = hasher.finalize();
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        Some(out)
    }

    /// Lowercase hex encoding of [`Self::active_simulation_rules_digest`].
    pub fn active_simulation_rules_digest_hex(&self) -> Option<String> {
        self.active_simulation_rules_digest().map(encode_hex_32)
    }
}

/// Latest read-only observation recorded by a [`MemoryRuleAction::Watch`] rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryWatchObservation {
    pub rule_id: String,
    pub sequence_number: u64,
    pub physical_address: u32,
    pub width: MemoryRuleWidth,
    pub value: u16,
    pub retrace_at: EmulatedInstant,
}

/// One rule evaluation outcome recorded for a committed VI boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedRuleOutcome {
    pub rule_id: String,
    pub sequence_number: u64,
    pub physical_address: u32,
    pub width: MemoryRuleWidth,
    pub action: MemoryRuleAction,
    pub observed_or_written_value: u16,
}

/// Deterministic audit report for one committed VI boundary pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViBoundaryExecutionReport {
    pub boundary_ordinal: u64,
    pub retrace_at: EmulatedInstant,
    pub applied: Vec<AppliedRuleOutcome>,
}

#[derive(Default)]
struct MemoryRuleEngine {
    netplay_active: bool,
    gs_button_pressed: bool,
    group: Option<MemoryRuleGroup>,
    globally_enabled: bool,
    fired_write_once: BTreeSet<u64>,
    boundary_ordinal: u64,
    watches: BTreeMap<u64, MemoryWatchObservation>,
    last_report: Option<ViBoundaryExecutionReport>,
}

impl MemoryRuleEngine {
    fn is_armed(&self) -> bool {
        self.globally_enabled
            && self
                .group
                .as_ref()
                .is_some_and(MemoryRuleGroup::has_any_enabled_rules)
    }

    fn active_simulation_digest(&self) -> Option<[u8; 32]> {
        if !self.globally_enabled {
            return None;
        }
        self.group
            .as_ref()
            .and_then(MemoryRuleGroup::active_simulation_rules_digest)
    }
}

thread_local! {
    /// Single-branch fast-path gate checked at every committed VI boundary.
    /// `false` on every rule-free or disabled run.
    static MEMORY_RULES_ARMED: Cell<bool> = const { Cell::new(false) };
    static MEMORY_RULES_ENGINE: RefCell<MemoryRuleEngine> = RefCell::new(MemoryRuleEngine::default());
}

fn sync_armed_flag(engine: &MemoryRuleEngine) {
    MEMORY_RULES_ARMED.with(|flag| flag.set(engine.is_armed()));
}

/// Set the offline GameShark button level on the simulation thread.
pub fn set_gameshark_button_pressed(pressed: bool) -> Result<(), MemoryRuleError> {
    MEMORY_RULES_ENGINE.with_borrow_mut(|engine| {
        if engine.netplay_active {
            return Err(MemoryRuleError::DisallowedInNetplay);
        }
        engine.gs_button_pressed = pressed;
        Ok(())
    })
}

/// Mark whether this thread is running an online netplay session.
///
/// Refuses to enter netplay if any memory rule group or WASM extension is
/// installed. Only the separate synced entry point can start with rules.
pub fn set_netplay_session_active(active: bool) -> Result<(), MemoryRuleError> {
    if active && crate::extension::has_installed_extension() {
        return Err(MemoryRuleError::DisallowedInNetplay);
    }
    MEMORY_RULES_ENGINE.with(|cell| {
        let mut engine = cell.borrow_mut();
        if active && (engine.netplay_active || engine.group.is_some()) {
            return Err(MemoryRuleError::DisallowedInNetplay);
        }
        if active {
            engine.gs_button_pressed = false;
        }
        if !active && engine.netplay_active {
            *engine = MemoryRuleEngine::default();
            sync_armed_flag(&engine);
        }
        engine.netplay_active = active;
        Ok(())
    })
}

/// Enter netplay once, before the runner offers its simulation fingerprint.
/// Only the GameShark importer can supply actions here. Check the complete
/// predicate tree because an activator can wrap a local button condition.
pub fn install_synced_netplay_rule_group(
    source: &str,
    expected: [u8; 32],
) -> Result<(), MemoryRuleError> {
    fn deterministic(predicate: &MemoryRulePredicate) -> bool {
        match predicate {
            MemoryRulePredicate::Always
            | MemoryRulePredicate::Eq { .. }
            | MemoryRulePredicate::Ne { .. } => true,
            MemoryRulePredicate::All(parts) => parts.iter().all(deterministic),
            MemoryRulePredicate::GsButton => false,
        }
    }

    if is_netplay_session_active()
        || has_installed_rules()
        || crate::extension::has_installed_extension()
    {
        return Err(MemoryRuleError::DisallowedInNetplay);
    }
    let group = parse_gameshark_rules("host-synced", "Host Cheats", source)?;
    if !group
        .rules()
        .iter()
        .all(|rule| deterministic(&rule.predicate))
    {
        return Err(MemoryRuleError::LocalButtonInNetplay);
    }
    if group.active_simulation_rules_digest() != Some(expected) {
        return Err(MemoryRuleError::SyncedDigestMismatch);
    }
    validate_group_against_live_session(&group)?;
    MEMORY_RULES_ENGINE.with_borrow_mut(|engine| {
        *engine = MemoryRuleEngine {
            netplay_active: true,
            group: Some(group),
            globally_enabled: true,
            ..Default::default()
        };
        sync_armed_flag(engine);
    });
    Ok(())
}

/// Whether this thread is currently marked as an online netplay session.
pub(crate) fn is_netplay_session_active() -> bool {
    MEMORY_RULES_ENGINE.with(|cell| cell.borrow().netplay_active)
}

/// Whether `[start, end)` overlaps any installed M1 mutating rule span
/// (including disabled, predicated, or KSEG-aliased rules).
pub(crate) fn writer_spans_overlap_m1(start: u32, end: u32) -> bool {
    if start >= end {
        return false;
    }
    MEMORY_RULES_ENGINE.with(|cell| {
        let engine = cell.borrow();
        let Some(group) = engine.group.as_ref() else {
            return false;
        };
        group.rules().iter().any(|rule| {
            if !rule.action.mutates_simulation() {
                return false;
            }
            let r_start = rule.address.physical();
            let r_end = rule.address.end_physical(rule.width);
            start < r_end && r_start < end
        })
    })
}

/// Check whether a physical byte range `[start, end)` overlaps any currently
/// registered executable code range (recompiler watched ranges, native overlay
/// images, or loaded C-lane sections).
pub(crate) fn is_executable_physical_range(start: u32, end: u32) -> bool {
    if start >= end {
        return false;
    }
    #[cfg(feature = "recomp-rs")]
    if crate::recompiled::is_executable_physical_range(start, end) {
        return true;
    }
    with_host(|host| {
        if host.sections.section_count() == 0 {
            return false;
        }
        let snapshot = host.sections.evidence_snapshot();
        let runtime_loads: BTreeMap<_, _> = snapshot
            .runtime_loads
            .into_iter()
            .map(|load| (load.section, load.load_vram))
            .collect();
        for loaded_idx in snapshot.loaded_sections {
            let Some(section) = snapshot.sections.get(loaded_idx) else {
                continue;
            };
            if section.size == 0 {
                continue;
            }
            let base_vram = runtime_loads
                .get(&loaded_idx)
                .copied()
                .unwrap_or(section.ram_addr);
            let phys_start = if (KSEG0_BASE..KSEG0_END).contains(&base_vram) {
                base_vram - KSEG0_BASE
            } else if (KSEG1_BASE..KSEG1_END).contains(&base_vram) {
                base_vram - KSEG1_BASE
            } else if base_vram < DEFAULT_RDRAM_SIZE as u32 {
                base_vram
            } else {
                continue;
            };
            let phys_end = phys_start.saturating_add(section.size);
            if start < phys_end && phys_start < end {
                return true;
            }
        }
        false
    })
}

fn validate_group_against_live_session(group: &MemoryRuleGroup) -> Result<(), MemoryRuleError> {
    let rdram_len = with_host(|host| {
        if host.runtime_rdram.is_null() {
            DEFAULT_RDRAM_SIZE
        } else {
            host.runtime_rdram_len.min(DEFAULT_RDRAM_SIZE)
        }
    });
    group.validate_against_rdram_len(rdram_len)?;
    for rule in group.rules() {
        if !rule.action.mutates_simulation() {
            continue;
        }
        let start = rule.address.physical();
        let end = rule.address.end_physical(rule.width);
        if is_executable_physical_range(start, end)
            || crate::extension::effect_writers_overlap(start, end)
        {
            return Err(MemoryRuleError::ExecutableAddressNotAllowed {
                rule_id: rule.rule_id.clone(),
                physical_start: start,
                physical_end: end,
            });
        }
    }
    Ok(())
}

/// Atomically validate and install a [`MemoryRuleGroup`] on the simulation
/// thread. If any validation check fails, the previously installed rule state
/// is left untouched.
///
/// Returns the canonical simulation rule-group SHA-256 digest, or `None` when
/// no simulation-mutating rule is currently enabled.
pub fn install_rule_group(group: MemoryRuleGroup) -> Result<Option<[u8; 32]>, MemoryRuleError> {
    let netplay = MEMORY_RULES_ENGINE.with(|cell| cell.borrow().netplay_active);
    if netplay {
        return Err(MemoryRuleError::DisallowedInNetplay);
    }
    validate_group_against_live_session(&group)?;
    MEMORY_RULES_ENGINE.with(|cell| {
        let mut engine = cell.borrow_mut();
        if engine.netplay_active {
            return Err(MemoryRuleError::DisallowedInNetplay);
        }
        engine.group = Some(group);
        engine.globally_enabled = true;
        engine.fired_write_once.clear();
        engine.watches.clear();
        engine.last_report = None;
        sync_armed_flag(&engine);
        Ok(engine.active_simulation_digest())
    })
}

/// Remove any installed memory rule group and disarm VI-boundary execution.
pub fn clear_rule_group() {
    MEMORY_RULES_ENGINE.with(|cell| {
        let mut engine = cell.borrow_mut();
        assert!(
            !engine.netplay_active || engine.group.is_none(),
            "cannot clear host cheats during netplay"
        );
        engine.group = None;
        engine.gs_button_pressed = false;
        engine.globally_enabled = false;
        engine.fired_write_once.clear();
        engine.watches.clear();
        engine.last_report = None;
        sync_armed_flag(&engine);
    });
}

/// Globally enable or disable the installed memory rule group without removing
/// it. When disabled, zero writes occur and execution is bit-identical to a
/// rule-free run.
pub fn set_rules_enabled(enabled: bool) -> Result<Option<[u8; 32]>, MemoryRuleError> {
    MEMORY_RULES_ENGINE.with(|cell| {
        let mut engine = cell.borrow_mut();
        if engine.netplay_active {
            return Err(MemoryRuleError::DisallowedInNetplay);
        }
        if enabled && !engine.globally_enabled {
            engine.fired_write_once.clear();
        }
        engine.globally_enabled = enabled;
        sync_armed_flag(&engine);
        Ok(engine.active_simulation_digest())
    })
}

/// Toggle one rule by `rule_id` in the installed group.
///
/// Re-enabling a previously disabled `WriteOnce` rule resets its one-shot latch
/// so it fires once on the next matching VI boundary.
pub fn set_rule_enabled(
    rule_id: &str,
    enabled: bool,
) -> Result<Option<[u8; 32]>, MemoryRuleError> {
    MEMORY_RULES_ENGINE.with(|cell| {
        let mut engine = cell.borrow_mut();
        if engine.netplay_active {
            return Err(MemoryRuleError::DisallowedInNetplay);
        }
        let Some(group) = engine.group.as_mut() else {
            return Err(MemoryRuleError::UnknownRuleId {
                rule_id: rule_id.to_owned(),
            });
        };
        let seq = group
            .rules()
            .iter()
            .find(|r| r.rule_id == rule_id)
            .map(|r| r.sequence_number)
            .ok_or_else(|| MemoryRuleError::UnknownRuleId {
                rule_id: rule_id.to_owned(),
            })?;
        let was_enabled = group.set_rule_enabled(rule_id, enabled)?;
        if enabled && !was_enabled {
            engine.fired_write_once.remove(&seq);
        }
        sync_armed_flag(&engine);
        Ok(engine.active_simulation_digest())
    })
}

/// Whether any rule group is installed on this thread.
pub fn has_installed_rules() -> bool {
    MEMORY_RULES_ENGINE.with(|cell| cell.borrow().group.is_some())
}

/// Whether any rule (watch or mutating) is currently armed to run at VI boundaries.
pub fn has_active_rules() -> bool {
    MEMORY_RULES_ARMED.with(Cell::get)
}

/// Canonical SHA-256 digest of the currently active simulation-mutating rules,
/// or `None` when no simulation rules are active (zero delta).
pub fn active_simulation_rules_digest() -> Option<[u8; 32]> {
    MEMORY_RULES_ENGINE.with(|cell| cell.borrow().active_simulation_digest())
}

/// Lowercase hex of [`active_simulation_rules_digest`].
pub fn active_simulation_rules_digest_hex() -> Option<String> {
    active_simulation_rules_digest().map(encode_hex_32)
}

/// Sorted `sequence_number`s of `WriteOnce` rules that have already fired in
/// this session (captured in save-state metadata and simulation state digests
/// when rules are active).
pub fn fired_write_once_sequence_numbers() -> Vec<u64> {
    MEMORY_RULES_ENGINE.with(|cell| cell.borrow().fired_write_once.iter().copied().collect())
}

/// Restore the `WriteOnce` fired-rule set (used on save-state load after
/// verifying [`active_simulation_rules_digest`] matches).
pub fn restore_fired_write_once_sequence_numbers(fired: &[u64]) {
    MEMORY_RULES_ENGINE.with(|cell| {
        let mut engine = cell.borrow_mut();
        engine.fired_write_once.clear();
        engine.fired_write_once.extend(fired.iter().copied());
    });
}

/// Snapshot of the latest read-only [`MemoryRuleAction::Watch`] observations,
/// ordered by `sequence_number`.
pub fn watch_observations() -> Vec<MemoryWatchObservation> {
    MEMORY_RULES_ENGINE.with(|cell| cell.borrow().watches.values().cloned().collect())
}

/// Report from the most recently executed VI boundary pass, if any.
pub fn last_execution_report() -> Option<ViBoundaryExecutionReport> {
    MEMORY_RULES_ENGINE.with(|cell| cell.borrow().last_report.clone())
}

/// Reset all thread-local memory rule state during session teardown.
pub(crate) fn reset_for_session() {
    MEMORY_RULES_ARMED.with(|flag| flag.set(false));
    MEMORY_RULES_ENGINE.with(|cell| *cell.borrow_mut() = MemoryRuleEngine::default());
}

/// Crate-private typed coherent RDRAM snapshot shared by M1 rules and M4
/// extension VI cell snapshots.
pub(crate) fn snapshot_coherent_rdram(
    address: RdramRuleAddress,
    width: MemoryRuleWidth,
) -> Result<u16, MemoryRuleError> {
    read_coherent_rdram(address, width)
}

/// Crate-private single-effect coherent RDRAM commit shared by M1 rules and M4
/// extension VI effect writes.
pub(crate) fn commit_single_coherent_rdram_write(
    owner_id: &str,
    address: RdramRuleAddress,
    width: MemoryRuleWidth,
    value: u16,
) -> Result<(), MemoryRuleError> {
    write_coherent_rdram(owner_id, address, width, value)
}

fn read_coherent_rdram(
    address: RdramRuleAddress,
    width: MemoryRuleWidth,
) -> Result<u16, MemoryRuleError> {
    let physical = address.physical();
    let end = address.end_physical(width);
    let (rdram, rdram_len) = with_host(|host| (host.runtime_rdram, host.runtime_rdram_len));
    if rdram.is_null() {
        return Err(MemoryRuleError::NoRegisteredRdram);
    }
    if end as usize > rdram_len.min(DEFAULT_RDRAM_SIZE) {
        return Err(MemoryRuleError::AddressOutOfRdramRange {
            raw_address: address.kseg0(),
            width,
            rdram_len: rdram_len.min(DEFAULT_RDRAM_SIZE),
        });
    }
    if crate::task_dispatch::has_gpu_resident_ranges() {
        if let Ok(range) = fn64_render::ir::PhysicalRange::try_new(physical, end) {
            let _ = crate::task_dispatch::sync_gpu_resident_rdram_range(range);
        }
    }
    // SAFETY: called strictly between guest steps on the simulation thread
    // against the live registered RDRAM allocation; bounds checked above.
    let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram) };
    match width {
        MemoryRuleWidth::U8 => {
            let b0 = unsafe { storage.read_u8(RdramAddr::from_offset(physical)) };
            Ok(u16::from(b0))
        }
        MemoryRuleWidth::U16 => {
            let hi = unsafe { storage.read_u8(RdramAddr::from_offset(physical)) };
            let lo = unsafe { storage.read_u8(RdramAddr::from_offset(physical + 1)) };
            Ok(u16::from_be_bytes([hi, lo]))
        }
    }
}

fn write_coherent_rdram(
    rule_id: &str,
    address: RdramRuleAddress,
    width: MemoryRuleWidth,
    value: u16,
) -> Result<(), MemoryRuleError> {
    let physical = address.physical();
    let end = address.end_physical(width);
    if is_executable_physical_range(physical, end) {
        return Err(MemoryRuleError::ExecutableAddressNotAllowed {
            rule_id: rule_id.to_owned(),
            physical_start: physical,
            physical_end: end,
        });
    }
    let (rdram, rdram_len) = with_host(|host| (host.runtime_rdram, host.runtime_rdram_len));
    if rdram.is_null() {
        return Err(MemoryRuleError::NoRegisteredRdram);
    }
    if end as usize > rdram_len.min(DEFAULT_RDRAM_SIZE) {
        return Err(MemoryRuleError::AddressOutOfRdramRange {
            raw_address: address.kseg0(),
            width,
            rdram_len: rdram_len.min(DEFAULT_RDRAM_SIZE),
        });
    }

    let bytes_u8 = [value as u8];
    let bytes_u16 = value.to_be_bytes();
    let bytes: &[u8] = match width {
        MemoryRuleWidth::U8 => &bytes_u8,
        MemoryRuleWidth::U16 => &bytes_u16,
    };

    #[cfg(feature = "recomp-rs")]
    {
        if !crate::recompiled::write_guest_physical(physical, bytes) {
            return Err(MemoryRuleError::WriteFailed { physical, width });
        }
        Ok(())
    }

    #[cfg(not(feature = "recomp-rs"))]
    {
        if let Ok(range) = fn64_render::ir::PhysicalRange::try_new(physical, end) {
            crate::task_dispatch::sync_and_always_invalidate_gpu_rdram_range(range);
        }
        // SAFETY: called strictly between guest steps on the simulation thread
        // against the live registered RDRAM allocation; bounds checked above.
        let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram) };
        for (index, &byte) in bytes.iter().enumerate() {
            unsafe {
                storage.write_u8(RdramAddr::from_offset(physical + index as u32), byte);
            }
        }
        Ok(())
    }
}

fn evaluate_predicate(
    predicate: &MemoryRulePredicate,
    gs_button_pressed: bool,
) -> Result<bool, MemoryRuleError> {
    match predicate {
        MemoryRulePredicate::Always => Ok(true),
        MemoryRulePredicate::GsButton => Ok(gs_button_pressed),
        MemoryRulePredicate::Eq {
            address,
            width,
            value,
        } => Ok(read_coherent_rdram(*address, *width)? == *value),
        MemoryRulePredicate::Ne {
            address,
            width,
            value,
        } => Ok(read_coherent_rdram(*address, *width)? != *value),
        MemoryRulePredicate::All(items) => {
            for item in items {
                if !evaluate_predicate(item, gs_button_pressed)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
    }
}

/// Execute all armed [`MemoryRuleEvent::OnViBoundary`] rules in strict
/// deterministic `sequence_number` order on the simulation thread.
///
/// Must only be called between guest steps (never while a guest coroutine is
/// active). Returns a typed error without silently corrupting memory if a rule
/// collides with a dynamically loaded executable range or lacks registered RDRAM.
pub fn try_execute_on_vi_boundary(
    retrace_at: EmulatedInstant,
) -> Result<ViBoundaryExecutionReport, MemoryRuleError> {
    if !MEMORY_RULES_ARMED.with(Cell::get) {
        return Ok(ViBoundaryExecutionReport {
            boundary_ordinal: MEMORY_RULES_ENGINE.with(|cell| cell.borrow().boundary_ordinal),
            retrace_at,
            applied: Vec::new(),
        });
    }

    // Clone the immutable rule snapshot and fired set out before touching
    // `HOST` / `RENDER_BACKEND` / `recompiled` so `MEMORY_RULES_ENGINE` is
    // never borrowed across coherent memory I/O.
    let (rules, mut fired_write_once, boundary_ordinal, gs_button_pressed) =
        MEMORY_RULES_ENGINE.with_borrow_mut(|engine| {
            engine.boundary_ordinal = engine.boundary_ordinal.saturating_add(1);
            let rules = engine
                .group
                .as_ref()
                .map(|group| group.rules().to_vec())
                .unwrap_or_default();
            (
                rules,
                engine.fired_write_once.clone(),
                engine.boundary_ordinal,
                engine.gs_button_pressed,
            )
        });

    let mut applied = Vec::new();
    let mut new_watches = Vec::new();

    for rule in rules {
        if !rule.enabled {
            continue;
        }
        match rule.event {
            MemoryRuleEvent::OnViBoundary => {}
        }
        if matches!(rule.action, MemoryRuleAction::WriteOnce { .. })
            && fired_write_once.contains(&rule.sequence_number)
        {
            continue;
        }
        if !evaluate_predicate(&rule.predicate, gs_button_pressed)? {
            continue;
        }
        match rule.action {
            MemoryRuleAction::Watch => {
                let value = read_coherent_rdram(rule.address, rule.width)?;
                new_watches.push(MemoryWatchObservation {
                    rule_id: rule.rule_id.clone(),
                    sequence_number: rule.sequence_number,
                    physical_address: rule.address.physical(),
                    width: rule.width,
                    value,
                    retrace_at,
                });
                applied.push(AppliedRuleOutcome {
                    rule_id: rule.rule_id,
                    sequence_number: rule.sequence_number,
                    physical_address: rule.address.physical(),
                    width: rule.width,
                    action: rule.action,
                    observed_or_written_value: value,
                });
            }
            MemoryRuleAction::WriteOnce { value } => {
                write_coherent_rdram(&rule.rule_id, rule.address, rule.width, value)?;
                fired_write_once.insert(rule.sequence_number);
                applied.push(AppliedRuleOutcome {
                    rule_id: rule.rule_id,
                    sequence_number: rule.sequence_number,
                    physical_address: rule.address.physical(),
                    width: rule.width,
                    action: rule.action,
                    observed_or_written_value: value,
                });
            }
            MemoryRuleAction::Freeze { value } => {
                write_coherent_rdram(&rule.rule_id, rule.address, rule.width, value)?;
                applied.push(AppliedRuleOutcome {
                    rule_id: rule.rule_id,
                    sequence_number: rule.sequence_number,
                    physical_address: rule.address.physical(),
                    width: rule.width,
                    action: rule.action,
                    observed_or_written_value: value,
                });
            }
        }
    }

    let report = ViBoundaryExecutionReport {
        boundary_ordinal,
        retrace_at,
        applied,
    };
    MEMORY_RULES_ENGINE.with(|cell| {
        let mut engine = cell.borrow_mut();
        engine.fired_write_once = fired_write_once;
        for watch in new_watches {
            engine.watches.insert(watch.sequence_number, watch);
        }
        engine.last_report = Some(report.clone());
    });
    Ok(report)
}

/// Internal VI-boundary hook invoked by `pi::timing::advance_device_time_step_inner`.
///
/// Zero-cost fast path when no memory rules are armed. Fails loudly if an
/// active rule violates data-only RDRAM invariants at runtime.
#[inline]
pub(crate) fn execute_on_vi_boundary(retrace_at: EmulatedInstant) {
    if !MEMORY_RULES_ARMED.with(Cell::get) {
        return;
    }
    if let Err(error) = try_execute_on_vi_boundary(retrace_at) {
        panic!("fn64 memory rule execution failed at VI boundary {retrace_at:?}: {error}");
    }
}

fn encode_hex_32(bytes: [u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests;
