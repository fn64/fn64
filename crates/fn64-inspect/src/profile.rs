//! `TitlePlugin` profile candidate synthesis from live session discoveries.
//!
//! Combines `scan_hooks` output, labeled RDRAM watches discovered through
//! interactive diffing, and symbol/function call census highlights into a
//! deterministic JSON draft and Rust `TitlePlugin` scaffold aligned with
//! `crates/fn64-shell/src/title.rs` and `crates/fn64-shell/src/hud_anchor.rs`.

use crate::census::{CallCensusReport, FunctionCensusEntry};
use crate::diff::{
    read_scan_value, validate_watch_scan_bytes, NamedWatch, ScanValueType, WatchRole,
};
use crate::{
    encode_hex, hex32, physical_offset, read_logical_bytes, InspectError, MatrixCandidate,
    ProjectionHookCandidate, RdramLayout, ScanHooksReport,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

pub const TITLE_PROFILE_DRAFT_SCHEMA_V1: &str = "fn64.inspect.title-profile-draft.v1";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HudAnchorDraft {
    pub anchor: String,
    pub ulx: f32,
    pub uly: f32,
    pub lrx: f32,
    pub lry: f32,
    pub width: f32,
    pub height: f32,
    pub cluster_count: usize,
    pub dl_addrs_hex: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WatchedAddressDraft {
    pub label: String,
    pub role: WatchRole,
    pub addr_hex: String,
    pub len: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value_type: Option<ScanValueType>,
    pub sample_hex: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_value: Option<f64>,
}

/// Recommended declarative `SettingDecl` matching `fn64-shell`'s real setting
/// keys (`"camera"`, `"hud-anchor"`) and scope constants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecommendedSettingDecl {
    pub key: String,
    pub scope: String,
    pub shell_const: String,
    pub rationale: String,
}

/// Recommended `TitlePlugin` trait hook method (`rich_presence_hook`,
/// `achievement_hook`, `audio_pack_hook`, `interpolation_hook`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecommendedHookDecl {
    pub trait_method: String,
    pub scope: String,
    pub rationale: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TitleProfileDraft {
    pub schema: String,
    pub title_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rom_sha256_hex: Option<String>,
    pub frame: u64,
    pub projection_hooks: Vec<ProjectionHookCandidate>,
    pub perspective_matrices: Vec<MatrixCandidate>,
    pub orthographic_hud_matrices: Vec<MatrixCandidate>,
    pub hud_anchors: Vec<HudAnchorDraft>,
    pub watched_addresses: Vec<WatchedAddressDraft>,
    pub hot_functions: Vec<FunctionCensusEntry>,
    pub recommended_settings: Vec<RecommendedSettingDecl>,
    pub recommended_hooks: Vec<RecommendedHookDecl>,
    pub rust_scaffold: String,
}

fn sanitize_rust_ident(raw: &str, fallback: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        return fallback.to_owned();
    }
    if trimmed.as_bytes()[0].is_ascii_digit() {
        format!("T_{trimmed}")
    } else {
        trimmed.to_owned()
    }
}

fn to_pascal_case(raw: &str) -> String {
    let clean = sanitize_rust_ident(raw, "DiscoveredTitle");
    let mut out = String::new();
    for part in clean.split('_').filter(|p| !p.is_empty()) {
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            out.push(first.to_ascii_uppercase());
            for rest in chars {
                out.push(rest.to_ascii_lowercase());
            }
        }
    }
    if out.is_empty() {
        "DiscoveredTitle".to_owned()
    } else {
        out
    }
}

fn to_screaming_snake(raw: &str) -> String {
    sanitize_rust_ident(raw, "WATCH").to_ascii_uppercase()
}

/// Synthesize a [`TitleProfileDraft`] from discovered hooks, registered watches,
/// and call census results.
#[allow(clippy::too_many_arguments)]
pub fn draft_title_profile(
    title_id: &str,
    rom_sha256_hex: Option<&str>,
    frame: u64,
    rdram: &[u8],
    layout: RdramLayout,
    hooks: &ScanHooksReport,
    watches: &[NamedWatch],
    census: &CallCensusReport,
) -> Result<TitleProfileDraft, InspectError> {
    // 1. Consolidate HUD texrect clusters and standalone HUD texrects into
    //    declarative anchor candidates.
    let mut hud_anchors = Vec::new();
    let mut clustered_addrs = BTreeSet::new();

    let rects_by_addr: BTreeMap<_, _> = hooks
        .hud_texrects
        .iter()
        .map(|r| (&r.dl_addr_hex, r))
        .collect();
    for cluster in &hooks.hud_texrect_clusters {
        let mut by_anchor = BTreeMap::new();
        for addr in &cluster.rect_dl_addrs_hex {
            let rect = rects_by_addr.get(addr).ok_or_else(|| {
                InspectError::InvalidArgument(format!(
                    "HUD cluster references missing rectangle {addr}"
                ))
            })?;
            clustered_addrs.insert(addr);
            let group = by_anchor
                .entry(&rect.anchor)
                .or_insert_with(|| HudAnchorDraft {
                    anchor: rect.anchor.clone(),
                    ulx: rect.ulx,
                    uly: rect.uly,
                    lrx: rect.lrx,
                    lry: rect.lry,
                    width: rect.width,
                    height: rect.height,
                    cluster_count: 0,
                    dl_addrs_hex: Vec::new(),
                });
            group.ulx = group.ulx.min(rect.ulx);
            group.lrx = group.lrx.max(rect.lrx);
            group.width = group.lrx - group.ulx;
            group.cluster_count += 1;
            group.dl_addrs_hex.push(addr.clone());
        }
        hud_anchors.extend(by_anchor.into_values());
    }

    for rect in &hooks.hud_texrects {
        if clustered_addrs.contains(&rect.dl_addr_hex) {
            continue;
        }
        hud_anchors.push(HudAnchorDraft {
            anchor: rect.anchor.clone(),
            ulx: rect.ulx,
            uly: rect.uly,
            lrx: rect.lrx,
            lry: rect.lry,
            width: rect.width,
            height: rect.height,
            cluster_count: 1,
            dl_addrs_hex: vec![rect.dl_addr_hex.clone()],
        });
    }

    // 2. Sample current live values for every registered RDRAM watch.
    validate_watch_scan_bytes(watches)?;
    let mut watched_addresses = Vec::with_capacity(watches.len());
    for watch in watches {
        let phys = physical_offset(watch.addr).ok_or(InspectError::OutOfBounds {
            addr: watch.addr,
            len: watch.len,
            rdram_len: rdram.len(),
        })?;
        let bytes = read_logical_bytes(rdram, phys, watch.len, layout)?;
        let sample_value = match watch.value_type {
            Some(vt) => {
                if watch.len < vt.byte_width() {
                    return Err(InspectError::InvalidArgument(format!(
                        "watch `{}` length {} is smaller than {:?} width {}",
                        watch.label,
                        watch.len,
                        vt,
                        vt.byte_width()
                    )));
                }
                read_scan_value(rdram, phys, vt, layout)?.numeric
            }
            None => None,
        };
        watched_addresses.push(WatchedAddressDraft {
            label: watch.label.clone(),
            role: watch.role,
            addr_hex: hex32(watch.addr),
            len: watch.len,
            value_type: watch.value_type,
            sample_hex: encode_hex(&bytes),
            sample_value,
        });
    }

    // 3. Derive declarative `SettingDecl` recommendations matching `fn64-shell`
    //    keys (`"camera"`, `"hud-anchor"`) and separate `TitlePlugin` hook
    //    recommendations (`rich_presence_hook`, `achievement_hook`,
    //    `audio_pack_hook`, `interpolation_hook`).
    let mut recommended_settings = Vec::new();
    let mut recommended_hooks = Vec::new();

    let has_projection = !hooks.projection_builders.is_empty()
        || !hooks.perspective_matrices.is_empty()
        || watched_addresses
            .iter()
            .any(|w| w.role == WatchRole::Camera);
    if has_projection {
        recommended_settings.push(RecommendedSettingDecl {
            key: "camera".to_owned(),
            scope: "Simulation".to_owned(),
            shell_const: "WIDESCREEN_CAMERA_SETTINGS".to_owned(),
            rationale: format!(
                "Discovered {} projection builder(s) and {} perspective matrix candidate(s).",
                hooks.projection_builders.len(),
                hooks.perspective_matrices.len()
            ),
        });
    }

    let has_hud = !hud_anchors.is_empty()
        || !hooks.orthographic_hud_matrices.is_empty()
        || watched_addresses.iter().any(|w| w.role == WatchRole::Hud);
    if has_hud {
        recommended_settings.push(RecommendedSettingDecl {
            key: "hud-anchor".to_owned(),
            scope: "Simulation (GuestMatrixMutation) | Presentation (ViewportPresentation)"
                .to_owned(),
            shell_const: "GUEST_HUD_ANCHOR_SETTING | VIEWPORT_HUD_ANCHOR_SETTING".to_owned(),
            rationale: format!(
                "Discovered {} HUD anchor group(s) and {} orthographic HUD matrix candidate(s); use GUEST_HUD_ANCHOR_SETTING when mutating guest matrices/DLs or VIEWPORT_HUD_ANCHOR_SETTING for presentation-only anchoring.",
                hud_anchors.len(),
                hooks.orthographic_hud_matrices.len()
            ),
        });
    }

    let has_rich_presence = watched_addresses
        .iter()
        .any(|w| w.role == WatchRole::RichPresence);
    if has_rich_presence {
        recommended_hooks.push(RecommendedHookDecl {
            trait_method: "rich_presence_hook".to_owned(),
            scope: "Presentation".to_owned(),
            rationale:
                "Read-only RDRAM watchers tagged `rich-presence` format Discord activity without mutating guest state."
                    .to_owned(),
        });
    }

    let has_achievement = watched_addresses
        .iter()
        .any(|w| w.role == WatchRole::Achievement);
    if has_achievement {
        recommended_hooks.push(RecommendedHookDecl {
            trait_method: "achievement_hook".to_owned(),
            scope: "Presentation".to_owned(),
            rationale:
                "Read-only RDRAM watchers tagged `achievement` evaluate edge-triggered unlocks without mutating guest state."
                    .to_owned(),
        });
    }

    let has_audio_track = watched_addresses
        .iter()
        .any(|w| w.role == WatchRole::AudioTrack);
    if has_audio_track {
        recommended_hooks.push(RecommendedHookDecl {
            trait_method: "audio_pack_hook".to_owned(),
            scope: "Presentation".to_owned(),
            rationale:
                "Read-only RDRAM watchers tagged `audio-track` select host soundtrack overrides via AudioPackHook."
                    .to_owned(),
        });
    }

    let has_interpolation = watched_addresses
        .iter()
        .any(|w| w.role == WatchRole::Interpolation);
    if has_interpolation {
        recommended_hooks.push(RecommendedHookDecl {
            trait_method: "interpolation_hook".to_owned(),
            scope: "Presentation".to_owned(),
            rationale:
                "Read-only RDRAM watchers tagged `interpolation` supply camera/entity transforms for 60/120 Hz presentation interpolation."
                    .to_owned(),
        });
    }

    let hot_functions: Vec<FunctionCensusEntry> =
        census.functions.iter().take(12).cloned().collect();

    // 4. Generate a deterministic Rust `TitlePlugin` scaffold with unique
    //    constant names and real `fn64-shell` setting constants.
    let pascal = to_pascal_case(title_id);
    let struct_name = format!("{pascal}Plugin");
    let settings_const_name = format!("{}_SETTINGS", to_screaming_snake(title_id));
    let mut scaffold = String::new();
    let _ = writeln!(
        scaffold,
        "// Generated by fn64-inspect ({TITLE_PROFILE_DRAFT_SCHEMA_V1}) at frame {frame}."
    );
    let _ = writeln!(
        scaffold,
        "// Verify every hook address and scope against the dual-run determinism gate before shipping."
    );
    let _ = writeln!(scaffold);
    for (idx, builder) in hooks.projection_builders.iter().enumerate() {
        let _ = writeln!(
            scaffold,
            "pub const PROJECTION_BUILDER_{idx}_VRAM: u32 = {};",
            builder.callee_vram_hex
        );
        let _ = writeln!(
            scaffold,
            "pub const PROJECTION_MATRIX_{idx}_VRAM: u32 = {};",
            builder.projection_matrix_vram_hex
        );
    }

    let mut used_watch_consts: BTreeSet<String> = BTreeSet::new();
    for watch in &watched_addresses {
        let base = to_screaming_snake(&watch.label);
        let mut candidate = format!("WATCH_{base}_VRAM");
        if used_watch_consts.contains(&candidate) {
            let mut suffix = 2usize;
            loop {
                let next = format!("WATCH_{base}_{suffix}_VRAM");
                if !used_watch_consts.contains(&next) {
                    candidate = next;
                    break;
                }
                suffix += 1;
            }
        }
        used_watch_consts.insert(candidate.clone());
        let _ = writeln!(
            scaffold,
            "pub const {candidate}: u32 = {}; // len={} role={:?}",
            watch.addr_hex, watch.len, watch.role
        );
    }

    let mut setting_entries = Vec::new();
    if has_projection {
        setting_entries.push("WIDESCREEN_CAMERA_SETTINGS[0]");
    }
    if has_hud {
        setting_entries
            .push("GUEST_HUD_ANCHOR_SETTING /* or VIEWPORT_HUD_ANCHOR_SETTING if viewport-only */");
    }

    let _ = writeln!(scaffold);
    if !setting_entries.is_empty() {
        let _ = writeln!(scaffold, "const {settings_const_name}: &[SettingDecl] = &[");
        for entry in &setting_entries {
            let _ = writeln!(scaffold, "    {entry},");
        }
        let _ = writeln!(scaffold, "];");
        let _ = writeln!(scaffold);
    }

    let _ = writeln!(scaffold, "pub struct {struct_name};");
    let _ = writeln!(scaffold);
    let _ = writeln!(scaffold, "impl TitlePlugin for {struct_name} {{");
    let _ = writeln!(
        scaffold,
        "    fn manifest(&self) -> &'static TitleManifest {{"
    );
    let _ = writeln!(
        scaffold,
        "        todo!(\"wire compiled TitleManifest for {{}}\", {title_id:?})"
    );
    let _ = writeln!(scaffold, "    }}");
    let _ = writeln!(scaffold);
    let _ = writeln!(
        scaffold,
        "    fn settings(&self) -> &'static [SettingDecl] {{"
    );
    if !setting_entries.is_empty() {
        let _ = writeln!(scaffold, "        {settings_const_name}");
    } else {
        let _ = writeln!(scaffold, "        &[]");
    }
    let _ = writeln!(scaffold, "    }}");

    if has_audio_track {
        let _ = writeln!(scaffold);
        let _ = writeln!(
            scaffold,
            "    fn audio_pack_hook(&self) -> Option<Arc<dyn AudioPackHook>> {{"
        );
        let _ = writeln!(
            scaffold,
            "        todo!(\"read audio-track WATCH_*_VRAM via RdramView\")"
        );
        let _ = writeln!(scaffold, "    }}");
    }
    if has_interpolation {
        let _ = writeln!(scaffold);
        let _ = writeln!(
            scaffold,
            "    fn interpolation_hook(&self) -> Option<Arc<dyn fn64_render_wgpu::TransformInterpolationHook>> {{"
        );
        let _ = writeln!(
            scaffold,
            "        todo!(\"read interpolation WATCH_*_VRAM via RdramView\")"
        );
        let _ = writeln!(scaffold, "    }}");
    }
    if has_rich_presence {
        let _ = writeln!(scaffold);
        let _ = writeln!(
            scaffold,
            "    fn rich_presence_hook(&self) -> Option<Arc<dyn crate::rich_presence::RichPresenceHook>> {{"
        );
        let _ = writeln!(
            scaffold,
            "        todo!(\"read rich-presence WATCH_*_VRAM via RdramView\")"
        );
        let _ = writeln!(scaffold, "    }}");
    }
    if has_achievement {
        let _ = writeln!(scaffold);
        let _ = writeln!(
            scaffold,
            "    fn achievement_hook(&self) -> Option<Arc<dyn crate::rich_presence::AchievementHook>> {{"
        );
        let _ = writeln!(
            scaffold,
            "        todo!(\"read achievement WATCH_*_VRAM via RdramView\")"
        );
        let _ = writeln!(scaffold, "    }}");
    }
    let _ = writeln!(scaffold, "}}");

    Ok(TitleProfileDraft {
        schema: TITLE_PROFILE_DRAFT_SCHEMA_V1.to_owned(),
        title_id: title_id.to_owned(),
        rom_sha256_hex: rom_sha256_hex.map(str::to_owned),
        frame,
        projection_hooks: hooks.projection_builders.clone(),
        perspective_matrices: hooks.perspective_matrices.clone(),
        orthographic_hud_matrices: hooks.orthographic_hud_matrices.clone(),
        hud_anchors,
        watched_addresses,
        hot_functions,
        recommended_settings,
        recommended_hooks,
        rust_scaffold: scaffold,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::census::CallCensusOptions;
    use crate::{compute_call_census, HudTexRectCandidate, SCAN_HOOKS_SCHEMA_V1};

    #[test]
    fn profile_draft_uses_real_shell_setting_keys_hooks_and_unique_watch_consts() {
        let rdram = vec![0u8; 0x200];
        let hooks = ScanHooksReport {
            deduplicated_roots: 0,
            schema: SCAN_HOOKS_SCHEMA_V1.to_owned(),
            layout: RdramLayout::WordNative,
            projection_builders: vec![],
            perspective_matrices: vec![],
            orthographic_hud_matrices: vec![],
            hud_texrects: vec![HudTexRectCandidate {
                dl_addr_hex: "0x00000100".to_owned(),
                ulx: 16.0,
                uly: 16.0,
                lrx: 48.0,
                lry: 32.0,
                width: 32.0,
                height: 16.0,
                dsdx_hex: None,
                dtdy_hex: None,
                anchor: "TopLeft".to_owned(),
            }],
            hud_texrect_clusters: vec![],
        };
        let watches = vec![
            NamedWatch {
                label: "hp".to_owned(),
                addr: 0x8000_0010,
                len: 2,
                value_type: Some(ScanValueType::U16),
                role: WatchRole::RichPresence,
            },
            NamedWatch {
                label: "HP".to_owned(),
                addr: 0x8000_0014,
                len: 2,
                value_type: Some(ScanValueType::U16),
                role: WatchRole::Achievement,
            },
            NamedWatch {
                label: "hp_2".to_owned(),
                addr: 0x8000_0018,
                len: 2,
                value_type: Some(ScanValueType::U16),
                role: WatchRole::Custom,
            },
            NamedWatch {
                label: "cam_mtx".to_owned(),
                addr: 0x8000_0040,
                len: 4,
                value_type: Some(ScanValueType::F32),
                role: WatchRole::Interpolation,
            },
        ];
        let census = compute_call_census(&[], &[], &CallCensusOptions::default());

        let draft = draft_title_profile(
            "hud-only-title",
            None,
            10,
            &rdram,
            RdramLayout::WordNative,
            &hooks,
            &watches,
            &census,
        )
        .unwrap();

        // HUD-only: only `"hud-anchor"` setting recommended (matching `fn64-shell`).
        assert_eq!(draft.recommended_settings.len(), 1);
        assert_eq!(draft.recommended_settings[0].key, "hud-anchor");
        assert!(draft.recommended_settings[0]
            .shell_const
            .contains("GUEST_HUD_ANCHOR_SETTING"));
        assert!(draft.recommended_settings[0]
            .shell_const
            .contains("VIEWPORT_HUD_ANCHOR_SETTING"));

        let hook_names: Vec<&str> = draft
            .recommended_hooks
            .iter()
            .map(|h| h.trait_method.as_str())
            .collect();
        assert_eq!(
            hook_names,
            vec![
                "rich_presence_hook",
                "achievement_hook",
                "interpolation_hook"
            ]
        );

        // Colliding labels `hp`, `HP`, and `hp_2` emit strictly unique const names.
        assert!(draft
            .rust_scaffold
            .contains("pub const WATCH_HP_VRAM: u32 = 0x80000010;"));
        assert!(draft
            .rust_scaffold
            .contains("pub const WATCH_HP_2_VRAM: u32 = 0x80000014;"));
        assert!(draft
            .rust_scaffold
            .contains("pub const WATCH_HP_2_2_VRAM: u32 = 0x80000018;"));
        let const_lines: Vec<&str> = draft
            .rust_scaffold
            .lines()
            .filter(|l| l.starts_with("pub const WATCH_"))
            .collect();
        let unique_const_names: BTreeSet<&str> = const_lines
            .iter()
            .map(|l| l.split(':').next().unwrap())
            .collect();
        assert_eq!(unique_const_names.len(), const_lines.len());
        assert!(draft.rust_scaffold.contains("GUEST_HUD_ANCHOR_SETTING"));
        assert!(draft.rust_scaffold.contains("fn interpolation_hook"));
        assert!(draft.rust_scaffold.contains("fn achievement_hook"));
    }
}
