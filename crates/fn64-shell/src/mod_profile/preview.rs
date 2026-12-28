//! User-facing preview formatting for resolved mod profiles (CLI & home UI).
//!
//! Displays source identity, ordered package/patch receipts, effect classes,
//! declared permissions, any conflicts, isolated final save location, and
//! keeps raw ROM/patch payload bytes completely out of diagnostics.

use std::path::PathBuf;

use super::extension::ModProfileExtensionPreview;
use super::manifest::Permission;
use super::receipt::{
    encode_hex_32, DerivedRomDigest, ProfileReceiptDigest, ProfileSimPolicyDigest, SourceRomDigest,
};
use fn64_rom_intake::PatchFormat;

/// Ordered receipt for one patch step shown in the pre-launch preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModProfilePatchPreview {
    pub step_index: usize,
    pub format: PatchFormat,
    pub path: String,
    pub input_sha256: [u8; 32],
    pub patch_sha256: [u8; 32],
    pub output_sha256: [u8; 32],
    pub patch_len: usize,
    pub output_len: usize,
    pub source_verified_by_patch: bool,
}

/// Structured preview snapshot produced before any child profile folder is
/// materialized or any save lock is taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModProfilePreview {
    pub profile_id: String,
    pub rom_path: PathBuf,
    pub profile_path: PathBuf,
    pub source_sha256: SourceRomDigest,
    pub derived_sha256: DerivedRomDigest,
    pub receipt_sha256: ProfileReceiptDigest,
    pub sim_policy_sha256: ProfileSimPolicyDigest,
    pub derived_header_title: String,
    pub packages: Vec<ModProfilePackagePreview>,
    pub effect_classes: Vec<&'static str>,
    pub permissions: Vec<Permission>,
    pub conflicts: Vec<String>,
    pub isolated_profile_root: PathBuf,
    pub isolated_save_path: PathBuf,
    pub isolated_states_dir: PathBuf,
    pub extension: Option<ModProfileExtensionPreview>,
    pub already_approved: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModProfilePackagePreview {
    pub id: String,
    pub version: String,
    pub permissions: Vec<Permission>,
    pub patches: Vec<ModProfilePatchPreview>,
    pub patch_count: usize,
    pub setting_count: usize,
    pub rule_file_count: usize,
    pub has_texture_pack: bool,
}

impl ModProfilePreview {
    /// Multi-line human-readable summary for CLI confirmation and logs.
    /// Uses full digests only where required and never embeds ROM or patch bytes.
    pub fn format_cli_summary(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "Mod profile `{}` (receipt {}, sim policy {})\n",
            self.profile_id,
            self.receipt_sha256.short_prefix(),
            self.sim_policy_sha256.short_prefix(),
        ));
        out.push_str(&format!(
            "  Source ROM : {} ({})\n",
            self.source_sha256.short_prefix(),
            self.rom_path.display()
        ));
        out.push_str(&format!(
            "  Derived ROM: {} ({})\n",
            self.derived_sha256.short_prefix(),
            self.derived_header_title
        ));
        out.push_str(&format!(
            "  Effects    : {}\n",
            if self.effect_classes.is_empty() {
                "none".to_owned()
            } else {
                self.effect_classes.join(", ")
            }
        ));
        let perms: Vec<&str> = self.permissions.iter().map(|p| p.token()).collect();
        out.push_str(&format!("  Permissions: {}\n", perms.join(", ")));
        out.push_str(&format!("  Packages   : {}\n", self.packages.len()));
        for (idx, pkg) in self.packages.iter().enumerate() {
            let pkg_perms: Vec<&str> = pkg.permissions.iter().map(|p| p.token()).collect();
            out.push_str(&format!(
                "    {}. {}@{} [patches={}, settings={}, rules={}, pack={}] perms=[{}]\n",
                idx + 1,
                pkg.id,
                pkg.version,
                pkg.patch_count,
                pkg.setting_count,
                pkg.rule_file_count,
                if pkg.has_texture_pack { "yes" } else { "no" },
                pkg_perms.join(", "),
            ));
            for patch in &pkg.patches {
                let p_hex = encode_hex_32(&patch.patch_sha256);
                let out_hex = encode_hex_32(&patch.output_sha256);
                out.push_str(&format!(
                    "       - step {} [{}] {} (patch {} -> out {})\n",
                    patch.step_index + 1,
                    patch.format.token(),
                    patch.path,
                    &p_hex[..16],
                    &out_hex[..16],
                ));
            }
        }
        if !self.conflicts.is_empty() {
            out.push_str(&format!("  Conflicts  : {}\n", self.conflicts.join("; ")));
        }
        if let Some(ext) = &self.extension {
            let mod_hex = encode_hex_32(&ext.module_sha256);
            out.push_str(&format!(
                "  Extension  : owner={} abi={} module={} ({}) E={} runtime={} policy=v{}\n",
                ext.owner_package,
                ext.abi,
                &mod_hex[..12],
                ext.path,
                ext.extension_digest.short_prefix(),
                ext.runtime_version,
                ext.policy_version,
            ));
            out.push_str(&format!(
                "    Events   : [{}]\n",
                ext.events.join(", ")
            ));
            out.push_str(&format!(
                "    Budgets  : fuel={}/event host_calls<={} puts<={} polls/VI<={}\n",
                ext.fuel_per_event, ext.max_host_calls, ext.max_puts, ext.max_polls_per_vi
            ));
            if !ext.cell_spans.is_empty() {
                let spans: Vec<String> = ext
                    .cell_spans
                    .iter()
                    .map(|(id, start, end, w)| format!("#{id}:{start:#010x}..{end:#010x}({w})"))
                    .collect();
                out.push_str(&format!("    Cells    : {}\n", spans.join(", ")));
            }
            if !ext.effect_actions.is_empty() {
                let actions: Vec<String> = ext
                    .effect_actions
                    .iter()
                    .map(|(id, cell, start, end, act)| {
                        format!("#{id}->cell#{cell}({start:#010x}..{end:#010x},{act})")
                    })
                    .collect();
                out.push_str(&format!("    Effects  : {}\n", actions.join(", ")));
            }
        }
        out.push_str(&format!(
            "  Save file  : {}\n",
            self.isolated_save_path.display()
        ));
        out.push_str(&format!(
            "  Save states: {}\n",
            self.isolated_states_dir.display()
        ));
        out.push_str("  Mode       : isolated offline dynamic runtime (no netplay/native AOT)\n");
        out
    }
}
