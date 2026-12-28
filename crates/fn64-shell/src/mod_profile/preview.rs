//! User-facing preview formatting for resolved mod profiles (CLI & home UI).
//!
//! Displays source identity, ordered package/patch receipts, effect classes,
//! declared permissions, any conflicts, isolated final save location, and
//! keeps raw ROM/patch payload bytes completely out of diagnostics.

use std::path::PathBuf;

use super::manifest::Permission;
use super::receipt::{DerivedRomDigest, ProfileReceiptDigest, ProfileSimPolicyDigest, SourceRomDigest};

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
    pub already_approved: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModProfilePackagePreview {
    pub id: String,
    pub version: String,
    pub permissions: Vec<Permission>,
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
        }
        if !self.conflicts.is_empty() {
            out.push_str(&format!("  Conflicts  : {}\n", self.conflicts.join("; ")));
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
