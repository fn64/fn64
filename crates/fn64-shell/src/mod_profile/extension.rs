//! Tier 3 M4: `fn64.mod-profile.v2` WASM extension schema, strict validation,
//! canonical `E` (`fn64.extension.v1`) digest encoding, preview formatting, and
//! feature-gated `wasmi` adapter construction.

use std::collections::BTreeSet;
use std::fmt;

#[cfg(feature = "wasm-extensions")]
use fn64_abi::extension::{
    compute_extension_ranges_digest, ExtensionCellGrant, ExtensionEffectGrant,
};
use fn64_abi::extension::{
    ExtensionDriverConfig, ExtensionEffectAction, HostConfirmedDataRange, MAX_CELLS, MAX_EFFECTS,
};
#[cfg(feature = "wasm-extensions")]
use fn64_abi::memory_rules::MemoryRuleAction;
use fn64_abi::memory_rules::{MemoryRule, MemoryRuleWidth, RdramRuleAddress};
use serde::Deserialize;

#[cfg(feature = "wasm-extensions")]
use fn64_abi::extension::{
    ExtensionAdapterFault, ExtensionEmittedEffect, ExtensionEventInput, ExtensionEventKind,
    ExtensionEventOutput, ExtensionRuntimeAdapter,
};
#[cfg(feature = "wasm-extensions")]
use sha2::{Digest, Sha256};

use super::manifest::{
    parse_sha256_hex, ManifestError, ModProfileManifest, PackageDecl, Permission, PinnedDirHandle,
    ProfileId, RelPath,
};
use super::receipt::{CanonicalEncoder, DerivedRomDigest};
#[cfg(feature = "wasm-extensions")]
use super::manifest::read_confined_rel_file_once_from;
use super::resolve::ModProfileError;

pub const MOD_PROFILE_SCHEMA_V2: &str = "fn64.mod-profile.v2";
pub const EXTENSION_ABI_V1: &str = "fn64.ext.v1";

pub const DOMAIN_EXTENSION_V1: &[u8] = b"fn64.extension.v1\0";
pub const DOMAIN_MOD_SIM_V2: &[u8] = b"fn64.mod.sim.v2\0";
pub const DOMAIN_MOD_RECEIPT_V2: &[u8] = b"fn64.mod.receipt.v2\0";

#[cfg(feature = "wasm-extensions")]
pub const EXTENSION_RUNTIME_VERSION: &str = fn64_extension_host::RUNTIME_VERSION;
#[cfg(not(feature = "wasm-extensions"))]
pub const EXTENSION_RUNTIME_VERSION: &str = "wasmi-2.0.6";

#[cfg(feature = "wasm-extensions")]
pub const EXTENSION_POLICY_VERSION: u32 = fn64_extension_host::POLICY_VERSION;
#[cfg(not(feature = "wasm-extensions"))]
pub const EXTENSION_POLICY_VERSION: u32 = 1;

/// Canonical `fn64.extension.v1` SHA-256 (`E`).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ExtensionDigest([u8; 32]);

impl ExtensionDigest {
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn to_hex(self) -> String {
        super::receipt::encode_hex_32(&self.0)
    }

    /// Short 12-hex diagnostic prefix (display only — never use for equality,
    /// filenames, or authorization).
    pub fn short_prefix(self) -> String {
        self.to_hex()[..12].to_owned()
    }
}

impl fmt::Display for ExtensionDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for ExtensionDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ExtensionDigest({})", self.short_prefix())
    }
}

/// Event subscription declared in `Extension.events` (sorted unique: Vi then Poll).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ExtensionEventDecl {
    Vi,
    Poll,
}

impl ExtensionEventDecl {
    pub const fn token(self) -> &'static str {
        match self {
            Self::Vi => "vi",
            Self::Poll => "poll",
        }
    }

    pub fn from_token(token: &str) -> Option<Self> {
        match token {
            "vi" => Some(Self::Vi),
            "poll" => Some(Self::Poll),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtensionCellDecl {
    pub id: u16,
    pub raw_address: u32,
    pub address: RdramRuleAddress,
    pub width: MemoryRuleWidth,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtensionEffectDecl {
    pub id: u16,
    pub cell: u16,
    pub action: ExtensionEffectAction,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionDecl {
    pub abi: String,
    pub path: RelPath,
    pub sha256: [u8; 32],
    pub target_sha256: [u8; 32],
    pub events: Vec<ExtensionEventDecl>,
    pub cells: Vec<ExtensionCellDecl>,
    pub effects: Vec<ExtensionEffectDecl>,
}

impl ExtensionDecl {
    pub fn has_event(&self, event: ExtensionEventDecl) -> bool {
        self.events.contains(&event)
    }

    pub fn required_permissions(&self) -> BTreeSet<Permission> {
        let mut perms = BTreeSet::new();
        if self.has_event(ExtensionEventDecl::Vi) {
            perms.insert(Permission::EventVi);
        }
        if self.has_event(ExtensionEventDecl::Poll) {
            perms.insert(Permission::EventPoll);
        }
        if !self.cells.is_empty() {
            perms.insert(Permission::SnapshotCells);
        }
        if !self.effects.is_empty() {
            perms.insert(Permission::EffectWrite);
        }
        perms
    }
}

/// Preview metadata rendered before user approval for a v2 WASM extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModProfileExtensionPreview {
    pub owner_package: String,
    pub abi: String,
    pub path: String,
    pub module_sha256: [u8; 32],
    pub extension_digest: ExtensionDigest,
    pub runtime_version: &'static str,
    pub policy_version: u32,
    pub events: Vec<&'static str>,
    pub cell_spans: Vec<(u16, u32, u32, &'static str)>,
    pub effect_actions: Vec<(u16, u16, u32, u32, &'static str)>,
    pub fuel_per_event: u64,
    pub max_host_calls: u32,
    pub max_puts: u32,
    pub max_polls_per_vi: u8,
}

/// Resolved, validated extension ready for approval and simulation-thread
/// installation.
pub struct ResolvedExtension {
    pub owner_package: String,
    pub extension_digest: ExtensionDigest,
    pub range_evidence_digest: [u8; 32],
    pub driver_config: ExtensionDriverConfig,
    pub preview: ModProfileExtensionPreview,
    #[cfg(feature = "wasm-extensions")]
    compiled: fn64_extension_host::CompiledExtension,
}

#[cfg(feature = "wasm-extensions")]
impl ResolvedExtension {
    /// Construct the simulation-thread-only [`ExtensionRuntimeAdapter`] backed
    /// by the precompiled `wasmi` module.
    pub fn into_runtime_parts(
        self,
    ) -> (ExtensionDriverConfig, Box<dyn ExtensionRuntimeAdapter>) {
        (
            self.driver_config,
            Box::new(WasmiExtensionAdapter(self.compiled)),
        )
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawExtension {
    abi: String,
    path: String,
    sha256: String,
    target_sha256: String,
    events: Vec<String>,
    cells: Vec<RawExtensionCell>,
    effects: Vec<RawExtensionEffect>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawExtensionCell {
    id: u16,
    address: u32,
    width: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawExtensionEffect {
    id: u16,
    cell: u16,
    action: String,
}

/// Strictly parse and validate a `RawExtension` block inside `fn64.mod-profile.v2`.
pub(super) fn parse_extension_decl(
    pkg_id: &ProfileId,
    output_sha256: [u8; 32],
    raw: RawExtension,
) -> Result<ExtensionDecl, ManifestError> {
    let pkg = pkg_id.as_str().to_owned();
    if raw.abi != EXTENSION_ABI_V1 {
        return Err(ManifestError::InvalidItem {
            package: pkg,
            item: "extension.abi".into(),
            constraint: format!(
                "unsupported extension ABI `{}` (expected `{EXTENSION_ABI_V1}`)",
                raw.abi
            ),
        });
    }
    let path = RelPath::parse(&raw.path)?;
    let sha256 = parse_sha256_hex(&raw.sha256)?;
    let target_sha256 = parse_sha256_hex(&raw.target_sha256)?;
    if target_sha256 != output_sha256 {
        return Err(ManifestError::InvalidItem {
            package: pkg,
            item: "extension.target_sha256".into(),
            constraint: "extension target_sha256 must match profile output_sha256".into(),
        });
    }

    if raw.events.is_empty() {
        return Err(ManifestError::InvalidItem {
            package: pkg,
            item: "extension.events".into(),
            constraint: "events must be nonempty".into(),
        });
    }
    let mut events = Vec::with_capacity(raw.events.len());
    for ev_str in raw.events {
        let ev = ExtensionEventDecl::from_token(&ev_str).ok_or_else(|| {
            ManifestError::InvalidItem {
                package: pkg.clone(),
                item: format!("extension.events.{ev_str}"),
                constraint: "unknown event token (expected `vi` or `poll`)".into(),
            }
        })?;
        if let Some(&prev) = events.last() {
            if prev == ev {
                return Err(ManifestError::InvalidItem {
                    package: pkg.clone(),
                    item: "extension.events".into(),
                    constraint: format!("duplicate event `{ev_str}`"),
                });
            }
            if prev > ev {
                return Err(ManifestError::InvalidItem {
                    package: pkg.clone(),
                    item: "extension.events".into(),
                    constraint: "events must be ordered `vi` before `poll`".into(),
                });
            }
        }
        events.push(ev);
    }

    if raw.cells.len() > MAX_CELLS {
        return Err(ManifestError::LimitExceeded {
            item: format!("{pkg}.extension.cells"),
            constraint: format!("cell count {} exceeds limit {MAX_CELLS}", raw.cells.len()),
        });
    }
    let mut cells = Vec::with_capacity(raw.cells.len());
    for (idx, raw_cell) in raw.cells.into_iter().enumerate() {
        if usize::from(raw_cell.id) != idx {
            return Err(ManifestError::InvalidItem {
                package: pkg.clone(),
                item: format!("extension.cells[{idx}].id"),
                constraint: format!("cell IDs must be dense 0-based indices (expected {idx}, got {})", raw_cell.id),
            });
        }
        let width = match raw_cell.width.as_str() {
            "u8" => MemoryRuleWidth::U8,
            "u16" => MemoryRuleWidth::U16,
            other => {
                return Err(ManifestError::InvalidItem {
                    package: pkg.clone(),
                    item: format!("extension.cells[{idx}].width"),
                    constraint: format!("unsupported cell width `{other}` (expected `u8` or `u16`)"),
                });
            }
        };
        let address = RdramRuleAddress::parse(raw_cell.address, width).map_err(|err| {
            ManifestError::InvalidItem {
                package: pkg.clone(),
                item: format!("extension.cells[{idx}].address"),
                constraint: err.to_string(),
            }
        })?;
        cells.push(ExtensionCellDecl {
            id: raw_cell.id,
            raw_address: raw_cell.address,
            address,
            width,
        });
    }

    if raw.effects.len() > MAX_EFFECTS {
        return Err(ManifestError::LimitExceeded {
            item: format!("{pkg}.extension.effects"),
            constraint: format!(
                "effect count {} exceeds limit {MAX_EFFECTS}",
                raw.effects.len()
            ),
        });
    }
    if !raw.effects.is_empty() && !events.contains(&ExtensionEventDecl::Vi) {
        return Err(ManifestError::InvalidItem {
            package: pkg.clone(),
            item: "extension.effects".into(),
            constraint: "effects require `vi` in extension.events".into(),
        });
    }
    let mut effects = Vec::with_capacity(raw.effects.len());
    let mut used_targets = BTreeSet::new();
    let mut writer_spans: Vec<(u32, u32, u16)> = Vec::with_capacity(raw.effects.len());
    for (idx, raw_eff) in raw.effects.into_iter().enumerate() {
        if usize::from(raw_eff.id) != idx {
            return Err(ManifestError::InvalidItem {
                package: pkg.clone(),
                item: format!("extension.effects[{idx}].id"),
                constraint: format!(
                    "effect IDs must be dense 0-based indices (expected {idx}, got {})",
                    raw_eff.id
                ),
            });
        }
        let Some(&target_cell) = cells.get(usize::from(raw_eff.cell)) else {
            return Err(ManifestError::InvalidItem {
                package: pkg.clone(),
                item: format!("extension.effects[{idx}].cell"),
                constraint: format!("references unknown cell {}", raw_eff.cell),
            });
        };
        if !used_targets.insert(raw_eff.cell) {
            return Err(ManifestError::InvalidItem {
                package: pkg.clone(),
                item: format!("extension.effects[{idx}].cell"),
                constraint: format!("at most one effect may target cell {}", raw_eff.cell),
            });
        }
        let action = match raw_eff.action.as_str() {
            "write-once" => ExtensionEffectAction::WriteOnce,
            "write" => ExtensionEffectAction::Write,
            other => {
                return Err(ManifestError::InvalidItem {
                    package: pkg.clone(),
                    item: format!("extension.effects[{idx}].action"),
                    constraint: format!(
                        "unsupported effect action `{other}` (expected `write-once` or `write`)"
                    ),
                });
            }
        };
        writer_spans.push((
            target_cell.address.physical(),
            target_cell.address.end_physical(target_cell.width),
            raw_eff.id,
        ));
        effects.push(ExtensionEffectDecl {
            id: raw_eff.id,
            cell: raw_eff.cell,
            action,
        });
    }
    writer_spans.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    for pair in writer_spans.windows(2) {
        if pair[1].0 < pair[0].1 {
            return Err(ManifestError::InvalidItem {
                package: pkg.clone(),
                item: format!("extension.effects[{}]", pair[1].2),
                constraint: format!(
                    "effect writer span overlaps effect {} at physical RDRAM {:#010x}..{:#010x}",
                    pair[0].2,
                    pair[1].0,
                    pair[0].1.min(pair[1].1)
                ),
            });
        }
    }

    Ok(ExtensionDecl {
        abi: raw.abi,
        path,
        sha256,
        target_sha256,
        events,
        cells,
        effects,
    })
}

const fn width_token(width: MemoryRuleWidth) -> &'static str {
    match width {
        MemoryRuleWidth::U8 => "u8",
        MemoryRuleWidth::U16 => "u16",
    }
}

/// Compute canonical `fn64.extension.v1` SHA-256 (`E`).
pub fn compute_extension_digest(
    owner_id: &str,
    decl: &ExtensionDecl,
    derived_sha256: DerivedRomDigest,
    grants: &BTreeSet<Permission>,
    runtime_version: &str,
    policy_version: u32,
    approved_range_evidence_digest: [u8; 32],
) -> ExtensionDigest {
    let mut enc = CanonicalEncoder::new(DOMAIN_EXTENSION_V1);
    enc.write_str(owner_id);
    enc.write_str(&decl.abi);
    enc.write_digest(&decl.sha256);
    enc.write_digest(derived_sha256.as_bytes());

    enc.write_array_len(decl.events.len());
    for ev in &decl.events {
        enc.write_str(ev.token());
    }

    enc.write_array_len(decl.cells.len());
    for cell in &decl.cells {
        enc.write_u32(cell.address.physical());
        enc.write_str(width_token(cell.width));
    }

    enc.write_array_len(decl.effects.len());
    for effect in &decl.effects {
        enc.write_u16(effect.cell);
        enc.write_str(effect.action.token());
    }

    let mut grant_tokens: Vec<&'static str> = grants.iter().map(|p| p.token()).collect();
    grant_tokens.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    enc.write_array_len(grant_tokens.len());
    for token in grant_tokens {
        enc.write_str(token);
    }

    enc.write_str(runtime_version);
    enc.write_u32(policy_version);
    enc.write_digest(&approved_range_evidence_digest);

    let (hash, _) = enc.finish_sha256();
    ExtensionDigest::from_bytes(hash)
}

/// Locate the sole extension owner in a v2 manifest, if any.
pub(super) fn find_manifest_extension<'a>(
    manifest: &'a ModProfileManifest,
) -> Option<(usize, &'a PackageDecl, &'a ExtensionDecl)> {
    manifest
        .packages
        .iter()
        .enumerate()
        .find_map(|(idx, pkg)| pkg.extension.as_ref().map(|ext| (idx, pkg, ext)))
}

/// Resolve, structurally admit, compile, and range-verify a v2 extension
/// during profile resolution (before approval or instantiation).
#[allow(clippy::too_many_arguments)]
pub(super) fn resolve_extension(
    manifest_dir_handle: &PinnedDirHandle,
    owner_pkg: &PackageDecl,
    decl: &ExtensionDecl,
    derived_sha256: DerivedRomDigest,
    merged_m1_rules: &[MemoryRule],
    confirmed_data_ranges: &[HostConfirmedDataRange],
) -> Result<ResolvedExtension, ModProfileError> {
    #[cfg(not(feature = "wasm-extensions"))]
    {
        let _ = (
            manifest_dir_handle,
            owner_pkg,
            decl,
            derived_sha256,
            merged_m1_rules,
            confirmed_data_ranges,
        );
        return Err(ModProfileError::WasmExtensionsFeatureDisabled);
    }

    #[cfg(feature = "wasm-extensions")]
    {
        use fn64_extension_host::{
            CompiledExtension, EffectAction, EffectSpec, ExtensionGrants, HostValueWidth,
            FUEL_PER_EVENT, MAX_HOST_CALLS_PER_EVENT, MAX_MODULE_BYTES, MAX_POLLS_PER_VI,
            MAX_PUT_CALLS_PER_EVENT,
        };

        let pkg = owner_pkg.id.to_string();
        let path_str = decl.path.to_string();

        // Check effect spans against all M1 mutating rules (including disabled/predicated).
        for effect in &decl.effects {
            let cell = decl.cells[usize::from(effect.cell)];
            let c_start = cell.address.physical();
            let c_end = cell.address.end_physical(cell.width);
            for rule in merged_m1_rules {
                if matches!(rule.action, MemoryRuleAction::Watch) {
                    continue;
                }
                let r_start = rule.address.physical();
                let r_end = rule.address.end_physical(rule.width);
                if c_start < r_end && r_start < c_end {
                    return Err(ModProfileError::MemoryRuleWriterOverlap {
                        first_rule: rule.rule_id.clone(),
                        second_rule: format!("{pkg}/extension/effect-{}", effect.id),
                        overlap_start: c_start.max(r_start),
                        overlap_end: c_end.min(r_end),
                    });
                }
            }
        }

        // Validate all supplied host classifications first (rejecting malformed
        // or overlapping host metadata), then scope the range evidence digest
        // and installed range table strictly to the deduplicated ranges
        // covering granted cells (empty array when no cells are declared).
        let _ = compute_extension_ranges_digest(confirmed_data_ranges).map_err(|err| {
            ModProfileError::Extension {
                package: pkg.clone(),
                path: path_str.clone(),
                detail: err.to_string(),
            }
        })?;
        let mut covering_set: BTreeSet<HostConfirmedDataRange> = BTreeSet::new();
        for cell in &decl.cells {
            let start = cell.address.physical();
            let end = cell.address.end_physical(cell.width);
            let Some(matched) = confirmed_data_ranges
                .iter()
                .find(|range| range.contains_span(start, end))
            else {
                return Err(ModProfileError::Extension {
                    package: pkg.clone(),
                    path: path_str.clone(),
                    detail: format!(
                        "cell {} at physical RDRAM {start:#010x}..{end:#010x} is not inside any host-confirmed non-executable data range",
                        cell.id
                    ),
                });
            };
            covering_set.insert(matched.clone());
        }
        let covering_ranges: Vec<HostConfirmedDataRange> = covering_set.into_iter().collect();
        let range_evidence_digest = compute_extension_ranges_digest(&covering_ranges).map_err(
            |err| ModProfileError::Extension {
                package: pkg.clone(),
                path: path_str.clone(),
                detail: err.to_string(),
            },
        )?;

        // Read the module binary ONCE from the pinned manifest directory handle.
        let bytes =
            read_confined_rel_file_once_from(manifest_dir_handle, &decl.path, MAX_MODULE_BYTES)?;
        let actual_sha: [u8; 32] = Sha256::digest(&bytes).into();
        if actual_sha != decl.sha256 {
            return Err(ModProfileError::Extension {
                package: pkg.clone(),
                path: path_str.clone(),
                detail: format!(
                    "SHA-256 mismatch (expected {}, got {})",
                    super::receipt::encode_hex_32(&decl.sha256),
                    super::receipt::encode_hex_32(&actual_sha),
                ),
            });
        }

        let ext_grants = decl.required_permissions();
        let host_grants = ExtensionGrants {
            event_vi: decl.has_event(ExtensionEventDecl::Vi),
            event_poll: decl.has_event(ExtensionEventDecl::Poll),
            snapshot_cells: !decl.cells.is_empty(),
            effect_write: !decl.effects.is_empty(),
        };
        let host_effects: Vec<EffectSpec> = decl
            .effects
            .iter()
            .map(|e| {
                let cell = decl.cells[usize::from(e.cell)];
                EffectSpec {
                    width: match cell.width {
                        MemoryRuleWidth::U8 => HostValueWidth::U8,
                        MemoryRuleWidth::U16 => HostValueWidth::U16,
                    },
                    action: match e.action {
                        ExtensionEffectAction::WriteOnce => EffectAction::WriteOnce,
                        ExtensionEffectAction::Write => EffectAction::Write,
                    },
                }
            })
            .collect();

        let compiled =
            CompiledExtension::compile(&bytes, host_grants, host_effects, Some(decl.sha256))
                .map_err(|err| ModProfileError::Extension {
                    package: pkg.clone(),
                    path: path_str.clone(),
                    detail: err.to_string(),
                })?;

        let extension_digest = compute_extension_digest(
            owner_pkg.id.as_str(),
            decl,
            derived_sha256,
            &ext_grants,
            EXTENSION_RUNTIME_VERSION,
            EXTENSION_POLICY_VERSION,
            range_evidence_digest,
        );

        let driver_cells: Vec<ExtensionCellGrant> = decl
            .cells
            .iter()
            .map(|c| ExtensionCellGrant {
                id: c.id,
                address: c.address,
                width: c.width,
            })
            .collect();
        let driver_effects: Vec<ExtensionEffectGrant> = decl
            .effects
            .iter()
            .map(|e| ExtensionEffectGrant {
                id: e.id,
                cell_id: e.cell,
                action: e.action,
            })
            .collect();

        let driver_config = ExtensionDriverConfig {
            extension_digest: *extension_digest.as_bytes(),
            module_sha256: decl.sha256,
            allow_vi: host_grants.event_vi,
            allow_poll: host_grants.event_poll,
            allow_snapshot_cells: host_grants.snapshot_cells,
            allow_effect_write: host_grants.effect_write,
            cells: driver_cells,
            effects: driver_effects,
            confirmed_data_ranges: covering_ranges,
        };

        let cell_spans = decl
            .cells
            .iter()
            .map(|c| {
                (
                    c.id,
                    c.address.physical(),
                    c.address.end_physical(c.width),
                    width_token(c.width),
                )
            })
            .collect();
        let effect_actions = decl
            .effects
            .iter()
            .map(|e| {
                let c = decl.cells[usize::from(e.cell)];
                (
                    e.id,
                    e.cell,
                    c.address.physical(),
                    c.address.end_physical(c.width),
                    e.action.token(),
                )
            })
            .collect();

        let preview = ModProfileExtensionPreview {
            owner_package: pkg.clone(),
            abi: decl.abi.clone(),
            path: path_str,
            module_sha256: decl.sha256,
            extension_digest,
            runtime_version: EXTENSION_RUNTIME_VERSION,
            policy_version: EXTENSION_POLICY_VERSION,
            events: decl.events.iter().map(|e| e.token()).collect(),
            cell_spans,
            effect_actions,
            fuel_per_event: FUEL_PER_EVENT,
            max_host_calls: MAX_HOST_CALLS_PER_EVENT,
            max_puts: MAX_PUT_CALLS_PER_EVENT,
            max_polls_per_vi: MAX_POLLS_PER_VI,
        };

        Ok(ResolvedExtension {
            owner_package: pkg,
            extension_digest,
            range_evidence_digest,
            driver_config,
            preview,
            compiled,
        })
    }
}

/// Shell-side adapter bridging `fn64_abi::extension::ExtensionRuntimeAdapter`
/// to `fn64_extension_host::CompiledExtension`.
#[cfg(feature = "wasm-extensions")]
pub struct WasmiExtensionAdapter(pub fn64_extension_host::CompiledExtension);

#[cfg(feature = "wasm-extensions")]
impl ExtensionRuntimeAdapter for WasmiExtensionAdapter {
    fn on_event(
        &mut self,
        input: &ExtensionEventInput<'_>,
    ) -> Result<ExtensionEventOutput, ExtensionAdapterFault> {
        let host_input = fn64_extension_host::EventInput {
            kind: match input.kind {
                ExtensionEventKind::Vi => fn64_extension_host::EventKind::Vi,
                ExtensionEventKind::Poll => fn64_extension_host::EventKind::Poll,
            },
            ordinal: input.ordinal,
            cycles: input.cycles,
            cells: input.cells,
            pads: input.pads,
            state: input.state,
            fired_effects_mask: input.fired_effects_mask,
        };
        self.0
            .execute_event(&host_input)
            .map(|out| ExtensionEventOutput {
                next_state: out.next_state,
                emitted_effect: out.emitted_effect.map(|e| ExtensionEmittedEffect {
                    effect_id: e.effect_id,
                    value: e.value,
                }),
            })
            .map_err(|fault| ExtensionAdapterFault {
                fault_code: fault.code.token(),
                detail: fault.detail,
            })
    }
}
