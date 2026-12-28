//! Canonical big-endian framing and distinct digest newtypes for M2 mod
//! profiles (`B`, `D`, `R`, `S`, and F1 texture pack tree hash).
//!
//! Domains:
//! - `fn64.pack.tree.v1\0`
//! - `fn64.mod.sim.v1\0`
//! - `fn64.mod.receipt.v1\0`

use std::fmt;

use fn64_boot_harness::{CartridgeSaveChip, TvType};
use fn64_rom_intake::PatchFormat;
use fn64_ui::SettingScope;
use sha2::{Digest, Sha256};

use super::extension::{ExtensionDigest, DOMAIN_MOD_RECEIPT_V2, DOMAIN_MOD_SIM_V2};
use super::manifest::{Permission, ProfileSettingValue, SemVerTriple};
use crate::memory_rules::MemoryRulesFormat;

pub const DOMAIN_PACK_TREE_V1: &[u8] = b"fn64.pack.tree.v1\0";
pub const DOMAIN_MOD_SIM_V1: &[u8] = b"fn64.mod.sim.v1\0";
pub const DOMAIN_MOD_RECEIPT_V1: &[u8] = b"fn64.mod.receipt.v1\0";

macro_rules! digest_newtype {
    ($name:ident, $doc:literal) => {
        #[doc = $doc]
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name([u8; 32]);

        impl $name {
            pub const fn from_bytes(bytes: [u8; 32]) -> Self {
                Self(bytes)
            }

            pub const fn as_bytes(&self) -> &[u8; 32] {
                &self.0
            }

            pub fn to_hex(self) -> String {
                encode_hex_32(&self.0)
            }

            /// Short 12-hex diagnostic prefix (display only — never use for
            /// equality, filenames, or authorization).
            pub fn short_prefix(self) -> String {
                self.to_hex()[..12].to_owned()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.to_hex())
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({})", stringify!($name), self.short_prefix())
            }
        }
    };
}

digest_newtype!(SourceRomDigest, "Normalized base ROM SHA-256 (`B`).");
digest_newtype!(DerivedRomDigest, "Final derived ROM SHA-256 (`D`).");
digest_newtype!(
    ProfileReceiptDigest,
    "Canonical `fn64.mod.receipt.v1` SHA-256 (`R`)."
);
digest_newtype!(
    ProfileSimPolicyDigest,
    "Canonical `fn64.mod.sim.v1` SHA-256 (`S`)."
);
digest_newtype!(
    PackTreeDigest,
    "Canonical `fn64.pack.tree.v1` SHA-256 over a flat F1 texture pack."
);

pub fn encode_hex_32(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

/// Closed lowercase host enum token for cartridge save chip.
pub const fn save_chip_token(chip: CartridgeSaveChip) -> &'static str {
    match chip {
        CartridgeSaveChip::None => "none",
        CartridgeSaveChip::Eeprom4k => "eeprom4k",
        CartridgeSaveChip::Eeprom16k => "eeprom16k",
        CartridgeSaveChip::SramBanked => "sram",
        CartridgeSaveChip::FlashRam => "flash",
    }
}

/// Closed lowercase host enum token for TV standard.
pub const fn tv_type_token(tv: TvType) -> &'static str {
    match tv {
        TvType::Ntsc => "ntsc",
        TvType::Pal => "pal",
        TvType::Mpal => "mpal",
    }
}

/// Closed lowercase host enum token for declarative setting scope.
pub const fn setting_scope_token(scope: SettingScope) -> &'static str {
    match scope {
        SettingScope::Simulation => "simulation",
        SettingScope::Presentation => "presentation",
    }
}

/// Deterministic big-endian canonical byte encoder.
pub struct CanonicalEncoder {
    buf: Vec<u8>,
}

impl CanonicalEncoder {
    pub fn new(domain: &[u8]) -> Self {
        let mut buf = Vec::with_capacity(256);
        buf.extend_from_slice(domain);
        Self { buf }
    }

    pub fn write_str(&mut self, s: &str) {
        let len = u32::try_from(s.len()).expect("canonical string fits u32");
        self.buf.extend_from_slice(&len.to_be_bytes());
        self.buf.extend_from_slice(s.as_bytes());
    }

    pub fn write_digest(&mut self, d: &[u8; 32]) {
        self.buf.extend_from_slice(d);
    }

    pub fn write_u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    pub fn write_u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    pub fn write_u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    pub fn write_i64(&mut self, v: i64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    pub fn write_bool(&mut self, v: bool) {
        self.buf.push(u8::from(v));
    }

    pub fn write_f32(&mut self, v: f32) {
        let canonical = if v == 0.0 { 0.0f32 } else { v };
        self.buf.extend_from_slice(&canonical.to_bits().to_be_bytes());
    }

    pub fn write_array_len(&mut self, len: usize) {
        let count = u32::try_from(len).expect("canonical array count fits u32");
        self.buf.extend_from_slice(&count.to_be_bytes());
    }

    pub fn write_option_tag(&mut self, present: bool) {
        self.buf.push(u8::from(present));
    }

    pub fn finish_bytes(self) -> Vec<u8> {
        self.buf
    }

    pub fn finish_sha256(self) -> ([u8; 32], Vec<u8>) {
        let digest: [u8; 32] = Sha256::digest(&self.buf).into();
        (digest, self.buf)
    }
}

/// Entry hashed under `fn64.pack.tree.v1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackTreeEntry {
    pub canonical_filename: String,
    pub length: u64,
    pub file_sha256: [u8; 32],
}

/// Compute `fn64.pack.tree.v1` over entries sorted by canonical filename bytes.
pub fn compute_pack_tree_digest(entries: &[PackTreeEntry]) -> PackTreeDigest {
    let mut sorted: Vec<&PackTreeEntry> = entries.iter().collect();
    sorted.sort_by(|a, b| a.canonical_filename.as_bytes().cmp(b.canonical_filename.as_bytes()));

    let mut enc = CanonicalEncoder::new(DOMAIN_PACK_TREE_V1);
    enc.write_array_len(sorted.len());
    for entry in sorted {
        enc.write_str(&entry.canonical_filename);
        enc.write_u64(entry.length);
        enc.write_digest(&entry.file_sha256);
    }
    let (hash, _) = enc.finish_sha256();
    PackTreeDigest::from_bytes(hash)
}

/// Patch tuple shared by `fn64.mod.sim.v1` and `fn64.mod.receipt.v1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CanonicalPatchTuple {
    pub format: PatchFormat,
    pub input_sha256: [u8; 32],
    pub patch_sha256: [u8; 32],
    pub output_sha256: [u8; 32],
}

/// Inputs for `fn64.mod.sim.v1` (`S`).
pub struct SimPolicyInput<'a> {
    pub source_sha256: SourceRomDigest,
    pub derived_sha256: DerivedRomDigest,
    pub patch_tuples: &'a [CanonicalPatchTuple],
    pub active_title_simulation_digest: [u8; 32],
    pub active_m1_rules_digest: Option<[u8; 32]>,
    pub save_chip: CartridgeSaveChip,
    pub tv_type: TvType,
}

/// Compute `S` (`fn64.mod.sim.v1`).
pub fn compute_sim_policy_digest(input: &SimPolicyInput<'_>) -> ProfileSimPolicyDigest {
    compute_sim_policy_digest_with_extension(input, None)
}

/// Compute `S` (`fn64.mod.sim.v1` when `extension_digest` is `None`, or
/// `fn64.mod.sim.v2` with `E` appended when `Some`). Never alters v1 hashes.
pub fn compute_sim_policy_digest_with_extension(
    input: &SimPolicyInput<'_>,
    extension_digest: Option<ExtensionDigest>,
) -> ProfileSimPolicyDigest {
    let domain = if extension_digest.is_some() {
        DOMAIN_MOD_SIM_V2
    } else {
        DOMAIN_MOD_SIM_V1
    };
    let mut enc = CanonicalEncoder::new(domain);
    enc.write_digest(input.source_sha256.as_bytes());
    enc.write_digest(input.derived_sha256.as_bytes());
    enc.write_array_len(input.patch_tuples.len());
    for tuple in input.patch_tuples {
        enc.write_str(tuple.format.token());
        enc.write_digest(&tuple.input_sha256);
        enc.write_digest(&tuple.patch_sha256);
        enc.write_digest(&tuple.output_sha256);
    }
    enc.write_digest(&input.active_title_simulation_digest);
    match input.active_m1_rules_digest {
        Some(digest) => {
            enc.write_option_tag(true);
            enc.write_digest(&digest);
        }
        None => enc.write_option_tag(false),
    }
    enc.write_str(save_chip_token(input.save_chip));
    enc.write_str(tv_type_token(input.tv_type));
    if let Some(ext) = extension_digest {
        enc.write_digest(ext.as_bytes());
    }
    let (hash, _) = enc.finish_sha256();
    ProfileSimPolicyDigest::from_bytes(hash)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptPatchRecord {
    pub tuple: CanonicalPatchTuple,
    pub patch_len: u64,
    pub output_len: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReceiptSettingRecord {
    pub key: String,
    pub value: ProfileSettingValue,
    pub scope: SettingScope,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptRulesRecord {
    pub format: MemoryRulesFormat,
    pub file_sha256: [u8; 32],
    pub target_sha256: [u8; 32],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReceiptPackRecord {
    pub tree_sha256: PackTreeDigest,
    pub target_sha256: [u8; 32],
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReceiptPackageRecord {
    pub id: String,
    pub version: SemVerTriple,
    pub dependencies: Vec<(String, SemVerTriple)>,
    pub permissions: Vec<Permission>,
    pub patches: Vec<ReceiptPatchRecord>,
    pub settings: Vec<ReceiptSettingRecord>,
    pub memory_rules: Vec<ReceiptRulesRecord>,
    pub texture_pack: Option<ReceiptPackRecord>,
}

pub struct ReceiptInput<'a> {
    pub schema: &'a str,
    pub id: &'a str,
    pub source_sha256: SourceRomDigest,
    pub source_len: u64,
    pub derived_sha256: DerivedRomDigest,
    pub derived_len: u64,
    pub sim_policy_sha256: ProfileSimPolicyDigest,
    pub packages: &'a [ReceiptPackageRecord],
}

/// Compute `R` (`fn64.mod.receipt.v1`) and return `(R, canonical_receipt_bytes)`.
pub fn compute_profile_receipt(input: &ReceiptInput<'_>) -> (ProfileReceiptDigest, Vec<u8>) {
    compute_profile_receipt_with_extension(input, None)
}

/// Compute `R` (`fn64.mod.receipt.v1` when `extension_digest` is `None`, or
/// `fn64.mod.receipt.v2` with `E` appended when `Some`). Never alters v1 hashes.
pub fn compute_profile_receipt_with_extension(
    input: &ReceiptInput<'_>,
    extension_digest: Option<ExtensionDigest>,
) -> (ProfileReceiptDigest, Vec<u8>) {
    let domain = if extension_digest.is_some() {
        DOMAIN_MOD_RECEIPT_V2
    } else {
        DOMAIN_MOD_RECEIPT_V1
    };
    let mut enc = CanonicalEncoder::new(domain);
    enc.write_str(input.schema);
    enc.write_str(input.id);
    enc.write_digest(input.source_sha256.as_bytes());
    enc.write_u64(input.source_len);
    enc.write_digest(input.derived_sha256.as_bytes());
    enc.write_u64(input.derived_len);
    enc.write_digest(input.sim_policy_sha256.as_bytes());

    enc.write_array_len(input.packages.len());
    for pkg in input.packages {
        enc.write_str(&pkg.id);
        enc.write_str(&pkg.version.canonical_string());

        let mut deps: Vec<&(String, SemVerTriple)> = pkg.dependencies.iter().collect();
        deps.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
        enc.write_array_len(deps.len());
        for (dep_id, dep_ver) in deps {
            enc.write_str(dep_id);
            enc.write_str(&dep_ver.canonical_string());
        }

        let mut perms: Vec<Permission> = pkg.permissions.clone();
        perms.sort_by(|a, b| a.token().as_bytes().cmp(b.token().as_bytes()));
        enc.write_array_len(perms.len());
        for perm in perms {
            enc.write_str(perm.token());
        }

        enc.write_array_len(pkg.patches.len());
        for patch in &pkg.patches {
            enc.write_str(patch.tuple.format.token());
            enc.write_digest(&patch.tuple.input_sha256);
            enc.write_digest(&patch.tuple.patch_sha256);
            enc.write_digest(&patch.tuple.output_sha256);
            enc.write_u64(patch.patch_len);
            enc.write_u64(patch.output_len);
        }

        let mut settings: Vec<&ReceiptSettingRecord> = pkg.settings.iter().collect();
        settings.sort_by(|a, b| a.key.as_bytes().cmp(b.key.as_bytes()));
        enc.write_array_len(settings.len());
        for setting in settings {
            enc.write_str(&setting.key);
            enc.write_str(setting.value.kind_token());
            match &setting.value {
                ProfileSettingValue::Bool(b) => enc.write_bool(*b),
                ProfileSettingValue::Enum(s) => enc.write_str(s),
                ProfileSettingValue::Int(i) => enc.write_i64(*i),
                ProfileSettingValue::Float(f) => enc.write_f32(*f),
            }
            enc.write_str(setting_scope_token(setting.scope));
        }

        enc.write_array_len(pkg.memory_rules.len());
        for rule in &pkg.memory_rules {
            enc.write_str(rule.format.token());
            enc.write_digest(&rule.file_sha256);
            enc.write_digest(&rule.target_sha256);
        }

        match pkg.texture_pack {
            Some(pack) => {
                enc.write_option_tag(true);
                enc.write_digest(pack.tree_sha256.as_bytes());
                enc.write_digest(&pack.target_sha256);
            }
            None => enc.write_option_tag(false),
        }
    }

    if let Some(ext) = extension_digest {
        enc.write_digest(ext.as_bytes());
    }

    let (hash, bytes) = enc.finish_sha256();
    (ProfileReceiptDigest::from_bytes(hash), bytes)
}

/// Recompute `R` directly from stored `receipt.bin` / approval bytes.
pub fn recompute_receipt_digest(canonical_bytes: &[u8]) -> Option<ProfileReceiptDigest> {
    if !canonical_bytes.starts_with(DOMAIN_MOD_RECEIPT_V1)
        && !canonical_bytes.starts_with(DOMAIN_MOD_RECEIPT_V2)
    {
        return None;
    }
    let digest: [u8; 32] = Sha256::digest(canonical_bytes).into();
    Some(ProfileReceiptDigest::from_bytes(digest))
}
