//! Tier 3 M2: Mod profiles (`fn64.mod-profile.v1`), canonical receipts (`B`, `D`,
//! `R`, `S`), isolated child profiles, and offline-only activation.

pub mod manifest;
pub mod preview;
pub mod receipt;
pub mod resolve;
#[cfg(test)]
mod tests;

#[allow(unused_imports)]
pub use manifest::{
    load_manifest_file, parse_manifest_bytes, parse_sha256_hex, ManifestError, ModProfileManifest,
    Permission, ProfileId, ProfileSettingValue, RelPath, SemVerTriple, MOD_PROFILE_SCHEMA_V1,
};
#[allow(unused_imports)]
pub use preview::{ModProfilePackagePreview, ModProfilePatchPreview, ModProfilePreview};
#[allow(unused_imports)]
pub use receipt::{
    compute_pack_tree_digest, compute_profile_receipt, compute_sim_policy_digest, encode_hex_32,
    recompute_receipt_digest, save_chip_token, setting_scope_token, tv_type_token,
    CanonicalPatchTuple, DerivedRomDigest, PackTreeDigest, PackTreeEntry, ProfileReceiptDigest,
    ProfileSimPolicyDigest, SourceRomDigest,
};
#[cfg(fn64_runtime_rom)]
#[allow(unused_imports)]
pub use resolve::resolve_mod_profile;
#[allow(unused_imports)]
pub use resolve::{
    approval_file_path, check_receipt_approved, child_profile_root,
    materialize_approved_child_profile, mod_profile_controller_pak_default, outer_data_root,
    record_receipt_approval, resolve_mod_profile_with, DiscoveredDerivedRom, ModProfileError,
    ResolvedModProfile, ResolvedTextureEntry, ResolvedTexturePack, RuleSequenceMapping,
};
