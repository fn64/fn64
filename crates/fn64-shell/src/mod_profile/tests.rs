use super::receipt::SimPolicyInput;
use super::*;
use crate::cli::RenderBackendKind;
use crate::profile_paths::ProfilePaths;
use fn64_boot_harness::{CartridgeSaveChip, TvType};
use fn64_render_wgpu::texture_pack::{encode_rgba8_png, TextureHash};
use fn64_rom_intake::normalize_rom_bytes;
use fn64_ui::{SettingDecl, SettingDefault, SettingKind, SettingScope, SettingValue};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

static TEST_SETTINGS: &[SettingDecl] = &[
    SettingDecl {
        key: "controller-pak",
        label: "Controller Pak",
        description: "Test simulation bool",
        scope: SettingScope::Simulation,
        requires_restart: true,
        kind: SettingKind::Bool,
        default: SettingDefault::Bool(false),
    },
    SettingDecl {
        key: "camera",
        label: "Camera",
        description: "Test simulation enum",
        scope: SettingScope::Simulation,
        requires_restart: false,
        kind: SettingKind::Enum {
            variants: &[("4:3", "4:3"), ("16:9", "16:9")],
        },
        default: SettingDefault::Enum("4:3"),
    },
    SettingDecl {
        key: "hud-opacity",
        label: "HUD Opacity",
        description: "Test presentation float",
        scope: SettingScope::Presentation,
        requires_restart: false,
        kind: SettingKind::FloatRange {
            min: 0.0,
            max: 1.0,
            decimals: 2,
        },
        default: SettingDefault::Float(1.0),
    },
    SettingDecl {
        key: "fog-start",
        label: "Fog Start",
        description: "Test presentation int",
        scope: SettingScope::Presentation,
        requires_restart: false,
        kind: SettingKind::IntRange {
            min: 0,
            max: 1000,
            suffix: "",
        },
        default: SettingDefault::Int(900),
    },
];

fn make_z64(seed: u8) -> Vec<u8> {
    let mut rom = vec![seed; 4096];
    rom[0..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
    rom[0x20..0x34].fill(b' ');
    rom[0x20..0x29].copy_from_slice(b"MODPROFT ");
    rom
}

fn sha_hex(bytes: &[u8]) -> String {
    let d: [u8; 32] = Sha256::digest(bytes).into();
    encode_hex_32(&d)
}

fn sha_arr(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn make_synthetic_z64(seed: u8) -> Vec<u8> {
    make_z64(seed)
}

fn sha256_hex(bytes: &[u8]) -> String {
    sha_hex(bytes)
}

fn make_ips_single_byte(source: &[u8], offset: usize, byte: u8) -> (Vec<u8>, Vec<u8>) {
    let mut derived = source.to_vec();
    derived[offset] = byte;
    (build_ips(offset, &[byte]), derived)
}

fn build_ips(offset: usize, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::from(&b"PATCH"[..]);
    out.push((offset >> 16) as u8);
    out.push((offset >> 8) as u8);
    out.push(offset as u8);
    out.extend_from_slice(&(data.len() as u16).to_be_bytes());
    out.extend_from_slice(data);
    out.extend_from_slice(b"EOF");
    out
}

fn synthetic_discover(
    save_chip: CartridgeSaveChip,
    tv_type: TvType,
) -> impl FnOnce(&fn64_rom_intake::NormalizedRomImage) -> Result<DiscoveredDerivedRom, ModProfileError>
{
    move |_img| {
        Ok(DiscoveredDerivedRom {
            save_chip,
            tv_type,
            setting_decls: TEST_SETTINGS,
            #[cfg(fn64_runtime_rom)]
            prepared_rom: None,
        })
    }
}

#[test]
fn manifest_rejects_bad_ids_versions_rel_paths_and_graph_violations() {
    let h = "0".repeat(64);

    // Grammar rejections
    assert!(ProfileId::parse("").is_err());
    assert!(ProfileId::parse("1bad").is_err());
    assert!(ProfileId::parse("Bad").is_err());
    assert!(ProfileId::parse("a/b").is_err());
    assert!(ProfileId::parse("ok.id_1-2").is_ok());

    assert!(SemVerTriple::parse("01.0.0").is_err());
    assert!(SemVerTriple::parse("1.2").is_err());
    assert!(SemVerTriple::parse("1.2.3.4").is_err());
    assert_eq!(SemVerTriple::parse("0.10.2").unwrap().canonical_string(), "0.10.2");

    assert!(RelPath::parse("/abs/file.ips").is_err());
    assert!(RelPath::parse("../escape.ips").is_err());
    assert!(RelPath::parse("./dot.ips").is_err());
    assert!(RelPath::parse("dir\\file.ips").is_err());
    assert!(RelPath::parse("CON.ips").is_err());
    assert!(RelPath::parse("sub/nul.txt").is_err());
    assert!(RelPath::parse("trail. ").is_err());
    assert!(RelPath::parse("trail.").is_err());
    assert!(RelPath::parse("a/b/c/d/e/f/g/h/i").is_err()); // 9 components > 8
    assert!(RelPath::parse("patches/step1.ips").is_ok());

    // Extra field rejected
    let extra = format!(
        r#"
schema = "fn64.mod-profile.v1"
id = "test-prof"
source_sha256 = "{h}"
output_sha256 = "{h}"
unexpected = 1
[[packages]]
id = "pkg-a"
version = "1.0.0"
dependencies = []
permissions = ["settings.simulation"]
patches = []
settings = [{{ key = "controller-pak", kind = "bool", value = true }}]
memory_rules = []
"#
    );
    assert!(matches!(
        parse_manifest_bytes(extra.as_bytes()),
        Err(ManifestError::Toml(_))
    ));

    // Missing dependency
    let missing_dep = format!(
        r#"
schema = "fn64.mod-profile.v1"
id = "test-prof"
source_sha256 = "{h}"
output_sha256 = "{h}"
[[packages]]
id = "pkg-a"
version = "1.0.0"
dependencies = [{{ id = "pkg-missing", version = "1.0.0" }}]
permissions = ["settings.simulation"]
patches = []
settings = [{{ key = "controller-pak", kind = "bool", value = true }}]
memory_rules = []
"#
    );
    assert!(matches!(
        parse_manifest_bytes(missing_dep.as_bytes()),
        Err(ManifestError::MissingDependency { .. })
    ));

    // Wrong dependency version
    let wrong_ver = format!(
        r#"
schema = "fn64.mod-profile.v1"
id = "test-prof"
source_sha256 = "{h}"
output_sha256 = "{h}"
[[packages]]
id = "pkg-a"
version = "1.0.0"
dependencies = []
permissions = ["settings.simulation"]
patches = []
settings = [{{ key = "controller-pak", kind = "bool", value = true }}]
memory_rules = []
[[packages]]
id = "pkg-b"
version = "1.0.0"
dependencies = [{{ id = "pkg-a", version = "2.0.0" }}]
permissions = []
patches = []
settings = []
memory_rules = []
"#
    );
    assert!(matches!(
        parse_manifest_bytes(wrong_ver.as_bytes()),
        Err(ManifestError::DependencyVersionMismatch { .. })
    ));

    // Cycle with chain
    let cycle = format!(
        r#"
schema = "fn64.mod-profile.v1"
id = "test-prof"
source_sha256 = "{h}"
output_sha256 = "{h}"
[[packages]]
id = "pkg-a"
version = "1.0.0"
dependencies = [{{ id = "pkg-b", version = "1.0.0" }}]
permissions = ["settings.simulation"]
patches = []
settings = [{{ key = "controller-pak", kind = "bool", value = true }}]
memory_rules = []
[[packages]]
id = "pkg-b"
version = "1.0.0"
dependencies = [{{ id = "pkg-a", version = "1.0.0" }}]
permissions = []
patches = []
settings = []
memory_rules = []
"#
    );
    assert!(matches!(
        parse_manifest_bytes(cycle.as_bytes()),
        Err(ManifestError::DependencyCycle { ref chain }) if chain.contains("pkg-a -> pkg-b -> pkg-a")
    ));

    // Prerequisite declared later than consumer (acyclic, out of order)
    let out_of_order = format!(
        r#"
schema = "fn64.mod-profile.v1"
id = "test-prof"
source_sha256 = "{h}"
output_sha256 = "{h}"
[[packages]]
id = "pkg-consumer"
version = "1.0.0"
dependencies = [{{ id = "pkg-base", version = "1.0.0" }}]
permissions = ["settings.simulation"]
patches = []
settings = [{{ key = "controller-pak", kind = "bool", value = true }}]
memory_rules = []
[[packages]]
id = "pkg-base"
version = "1.0.0"
dependencies = []
permissions = []
patches = []
settings = []
memory_rules = []
"#
    );
    assert!(matches!(
        parse_manifest_bytes(out_of_order.as_bytes()),
        Err(ManifestError::DependencyOutOfOrder { .. })
    ));

    // Empty profile rejected
    let empty_prof = format!(
        r#"
schema = "fn64.mod-profile.v1"
id = "test-prof"
source_sha256 = "{h}"
output_sha256 = "{h}"
[[packages]]
id = "pkg-empty"
version = "1.0.0"
dependencies = []
permissions = []
patches = []
settings = []
memory_rules = []
"#
    );
    assert!(matches!(
        parse_manifest_bytes(empty_prof.as_bytes()),
        Err(ManifestError::EmptyProfile)
    ));

    // Two texture packs rejected
    let two_packs = format!(
        r#"
schema = "fn64.mod-profile.v1"
id = "test-prof"
source_sha256 = "{h}"
output_sha256 = "{h}"
[[packages]]
id = "pkg-1"
version = "1.0.0"
dependencies = []
permissions = ["textures.present"]
patches = []
settings = []
memory_rules = []
[packages.texture_pack]
path = "pack1"
tree_sha256 = "{h}"
target_sha256 = "{h}"
[[packages]]
id = "pkg-2"
version = "1.0.0"
dependencies = []
permissions = ["textures.present"]
patches = []
settings = []
memory_rules = []
[packages.texture_pack]
path = "pack2"
tree_sha256 = "{h}"
target_sha256 = "{h}"
"#
    );
    assert!(matches!(
        parse_manifest_bytes(two_packs.as_bytes()),
        Err(ManifestError::LimitExceeded { .. })
    ));

    // Float coercion from integer rejected
    let coerced = format!(
        r#"
schema = "fn64.mod-profile.v1"
id = "test-prof"
source_sha256 = "{h}"
output_sha256 = "{h}"
[[packages]]
id = "pkg-a"
version = "1.0.0"
dependencies = []
permissions = ["settings.presentation"]
patches = []
settings = [{{ key = "hud-opacity", kind = "float", value = 1 }}]
memory_rules = []
"#
    );
    assert!(matches!(
        parse_manifest_bytes(coerced.as_bytes()),
        Err(ManifestError::InvalidItem { .. })
    ));
}

#[test]
fn resolves_full_profile_validates_overlaps_permissions_relocation_and_warm_cache_corruption() {
    let tmp = tempfile::tempdir().unwrap();
    let outer_root = tmp.path().join("outer-profile");
    let outer_paths = ProfilePaths::resolve(Some(&outer_root));

    let prof_dir = tmp.path().join("mod-bundle");
    fs::create_dir_all(prof_dir.join("patches")).unwrap();
    fs::create_dir_all(prof_dir.join("rules")).unwrap();
    fs::create_dir_all(prof_dir.join("textures")).unwrap();

    let base_rom = make_z64(0x10);
    let base_sha = sha_hex(&base_rom);
    let rom_path = tmp.path().join("base.z64");
    fs::write(&rom_path, &base_rom).unwrap();

    let ips1 = build_ips(64, &[0x55]);
    let mut derived_rom = base_rom.clone();
    derived_rom[64] = 0x55;
    let derived_sha = sha_hex(&derived_rom);
    fs::write(prof_dir.join("patches/step1.ips"), &ips1).unwrap();

    let rules_gs = b"81100000 1234\n80100004 00AA\n";
    fs::write(prof_dir.join("rules/mod.gs"), rules_gs).unwrap();

    let tex_hash = TextureHash::from_rgba8(2, 2, &[255, 0, 0, 255].repeat(4)).unwrap();
    let tex_name = format!("{tex_hash}.png");
    let png_bytes = encode_rgba8_png(2, 2, &[0, 255, 0, 255].repeat(4)).unwrap();
    fs::write(prof_dir.join("textures").join(&tex_name), &png_bytes).unwrap();
    let tree_sha = compute_pack_tree_digest(&[PackTreeEntry {
        canonical_filename: tex_name.clone(),
        length: png_bytes.len() as u64,
        file_sha256: sha_arr(&png_bytes),
    }])
    .to_hex();

    let manifest_toml = format!(
        r#"
schema = "fn64.mod-profile.v1"
id = "synthetic-full"
source_sha256 = "{base_sha}"
output_sha256 = "{derived_sha}"

[[packages]]
id = "core-patch"
version = "1.0.0"
dependencies = []
permissions = ["image.patch", "settings.simulation", "settings.presentation"]
patches = [{{ path = "patches/step1.ips", sha256 = "{}", format = "ips", input_sha256 = "{base_sha}", output_sha256 = "{derived_sha}" }}]
settings = [
  {{ key = "controller-pak", kind = "bool", value = true }},
  {{ key = "hud-opacity", kind = "float", value = 0.5 }},
]
memory_rules = []

[[packages]]
id = "extras"
version = "0.2.0"
dependencies = [{{ id = "core-patch", version = "1.0.0" }}]
permissions = ["memory.read", "memory.write", "textures.present"]
patches = []
settings = []
memory_rules = [{{ path = "rules/mod.gs", sha256 = "{}", format = "gameshark", target_sha256 = "{derived_sha}" }}]
[packages.texture_pack]
path = "textures"
tree_sha256 = "{tree_sha}"
target_sha256 = "{derived_sha}"
"#,
        sha_hex(&ips1),
        sha_hex(rules_gs),
    );
    let manifest_path = prof_dir.join("profile.toml");
    fs::write(&manifest_path, &manifest_toml).unwrap();

    // Non-wgpu renderer rejected when pack declared.
    let parsed = load_manifest_file(&manifest_path).unwrap();
    let source = normalize_rom_bytes(base_rom.clone()).unwrap();
    assert!(matches!(
        resolve_mod_profile_with(
            parsed.clone(),
            &prof_dir,
            &rom_path,
            &manifest_path,
            source.clone(),
            &outer_paths,
            RenderBackendKind::Reference,
            synthetic_discover(CartridgeSaveChip::SramBanked, TvType::Ntsc),
        ),
        Err(ModProfileError::TexturePackRequiresWgpu { .. })
    ));

    // Full wgpu resolution succeeds.
    let resolved = resolve_mod_profile_with(
        parsed,
        &prof_dir,
        &rom_path,
        &manifest_path,
        source.clone(),
        &outer_paths,
        RenderBackendKind::Wgpu,
        synthetic_discover(CartridgeSaveChip::SramBanked, TvType::Ntsc),
    )
    .expect("resolve full profile");

    assert_eq!(resolved.derived_image.bytes, derived_rom);
    assert_eq!(resolved.rule_sequence_map.len(), 2);
    assert_eq!(resolved.rule_sequence_map[0].final_sequence, 1);
    assert_eq!(resolved.rule_sequence_map[1].final_sequence, 2);
    assert_eq!(
        resolved.title_settings_overrides.get("controller-pak"),
        Some(&SettingValue::Bool(true))
    );
    assert!(!resolved.preview.already_approved);
    assert!(
        !resolved.child_profile_root.exists(),
        "preview must not materialize child profile"
    );

    // Materialize before approval must fail closed without creating folders.
    assert!(matches!(
        materialize_approved_child_profile(&resolved, &outer_paths),
        Err(ModProfileError::ApprovalRequired { .. })
    ));
    assert!(!resolved.child_profile_root.exists());

    // Relocating identical profile directory produces IDENTICAL B, D, S, R!
    let relocated_dir = tmp.path().join("relocated-bundle");
    fs::create_dir_all(relocated_dir.join("patches")).unwrap();
    fs::create_dir_all(relocated_dir.join("rules")).unwrap();
    fs::create_dir_all(relocated_dir.join("textures")).unwrap();
    fs::write(relocated_dir.join("patches/step1.ips"), &ips1).unwrap();
    fs::write(relocated_dir.join("rules/mod.gs"), rules_gs).unwrap();
    fs::write(relocated_dir.join("textures").join(&tex_name), &png_bytes).unwrap();
    let relocated_manifest_path = relocated_dir.join("profile.toml");
    fs::write(&relocated_manifest_path, &manifest_toml).unwrap();
    let relocated = resolve_mod_profile_with(
        load_manifest_file(&relocated_manifest_path).unwrap(),
        &relocated_dir,
        &rom_path,
        &relocated_manifest_path,
        source,
        &outer_paths,
        RenderBackendKind::Wgpu,
        synthetic_discover(CartridgeSaveChip::SramBanked, TvType::Ntsc),
    )
    .expect("resolve relocated profile");
    assert_eq!(relocated.source_sha256, resolved.source_sha256);
    assert_eq!(relocated.derived_sha256, resolved.derived_sha256);
    assert_eq!(relocated.sim_policy_sha256, resolved.sim_policy_sha256);
    assert_eq!(relocated.receipt_sha256, resolved.receipt_sha256);

    // Record approval -> materialize succeeds and writes receipt.bin + private pack copy.
    record_receipt_approval(
        &outer_paths,
        resolved.receipt_sha256,
        &resolved.canonical_receipt_bytes,
    )
    .expect("record approval");
    let staged = materialize_approved_child_profile(&resolved, &outer_paths)
        .expect("materialize")
        .expect("staged texture pack");
    assert_eq!(staged.matched_count(), 1);
    assert!(resolved.child_profile_root.join("receipt.bin").is_file());

    // Warm cache corruption: mutate cached texture pack file -> must fail closed!
    let cached_tex = resolved
        .texture_pack
        .as_ref()
        .unwrap()
        .private_cache_dir(&resolved.child_profile_paths, resolved.derived_sha256)
        .join(&tex_name);
    let mut bad_tex = png_bytes.clone();
    bad_tex[0] ^= 0xFF;
    fs::write(&cached_tex, &bad_tex).unwrap();
    assert!(matches!(
        materialize_approved_child_profile(&resolved, &outer_paths),
        Err(ModProfileError::CorruptStoredArtifact { .. })
    ));

    // Restore cached texture, corrupt receipt.bin -> must fail closed!
    fs::write(&cached_tex, &png_bytes).unwrap();
    fs::write(resolved.child_profile_root.join("receipt.bin"), b"corrupt").unwrap();
    assert!(matches!(
        materialize_approved_child_profile(&resolved, &outer_paths),
        Err(ModProfileError::CorruptStoredArtifact { .. })
    ));
}

#[test]
fn rejects_aliased_writer_overlap_duplicate_setting_unknown_key_and_surplus_grant() {
    let tmp = tempfile::tempdir().unwrap();
    let outer_paths = ProfilePaths::resolve(Some(&tmp.path().join("outer")));
    let base_rom = make_z64(0x20);
    let base_sha = sha_hex(&base_rom);
    let rom_path = tmp.path().join("base.z64");
    fs::write(&rom_path, &base_rom).unwrap();
    let source = normalize_rom_bytes(base_rom).unwrap();

    // 1. KSEG0 U16 at 0x8010_0000 overlaps KSEG1 U8 at 0xA010_0001 (even when disabled!).
    let overlap_toml = br#"
version = 1
[[rules]]
rule-id = "w16"
sequence-number = 1
enabled = false
address = "0x8010_0000"
width = "u16"
action = "freeze"
value = "0x1234"
[[rules]]
rule-id = "w8-alias"
sequence-number = 2
enabled = true
address = "0xA010_0001"
width = "u8"
action = "write-once"
value = "0x55"
"#;
    fs::write(tmp.path().join("overlap.toml"), overlap_toml).unwrap();
    let overlap_prof = format!(
        r#"
schema = "fn64.mod-profile.v1"
id = "overlap-test"
source_sha256 = "{base_sha}"
output_sha256 = "{base_sha}"
[[packages]]
id = "pkg-a"
version = "1.0.0"
dependencies = []
permissions = ["memory.read", "memory.write"]
patches = []
settings = []
memory_rules = [{{ path = "overlap.toml", sha256 = "{}", format = "toml", target_sha256 = "{base_sha}" }}]
"#,
        sha_hex(overlap_toml)
    );
    let err = resolve_mod_profile_with(
        parse_manifest_bytes(overlap_prof.as_bytes()).unwrap(),
        tmp.path(),
        &rom_path,
        Path::new("profile.toml"),
        source.clone(),
        &outer_paths,
        RenderBackendKind::Wgpu,
        synthetic_discover(CartridgeSaveChip::None, TvType::Ntsc),
    )
    .err()
    .expect("aliased U16/U8 writer overlap must fail");
    assert!(matches!(err, ModProfileError::MemoryRuleWriterOverlap { .. }), "{err:?}");

    // 2. Duplicate setting key (even with equal values) rejected.
    let dup_setting = format!(
        r#"
schema = "fn64.mod-profile.v1"
id = "dup-setting"
source_sha256 = "{base_sha}"
output_sha256 = "{base_sha}"
[[packages]]
id = "pkg-a"
version = "1.0.0"
dependencies = []
permissions = ["settings.simulation"]
patches = []
settings = [
  {{ key = "controller-pak", kind = "bool", value = true }},
  {{ key = "controller-pak", kind = "bool", value = true }},
]
memory_rules = []
"#
    );
    assert!(matches!(
        resolve_mod_profile_with(
            parse_manifest_bytes(dup_setting.as_bytes()).unwrap(),
            tmp.path(),
            &rom_path,
            Path::new("profile.toml"),
            source.clone(),
            &outer_paths,
            RenderBackendKind::Wgpu,
            synthetic_discover(CartridgeSaveChip::None, TvType::Ntsc),
        ),
        Err(ModProfileError::Setting { .. })
    ));

    // 3. Unknown / special boot key `save-type` rejected.
    let special_key = format!(
        r#"
schema = "fn64.mod-profile.v1"
id = "special-key"
source_sha256 = "{base_sha}"
output_sha256 = "{base_sha}"
[[packages]]
id = "pkg-a"
version = "1.0.0"
dependencies = []
permissions = ["settings.simulation"]
patches = []
settings = [{{ key = "save-type", kind = "enum", value = "sram" }}]
memory_rules = []
"#
    );
    assert!(matches!(
        resolve_mod_profile_with(
            parse_manifest_bytes(special_key.as_bytes()).unwrap(),
            tmp.path(),
            &rom_path,
            Path::new("profile.toml"),
            source.clone(),
            &outer_paths,
            RenderBackendKind::Wgpu,
            synthetic_discover(CartridgeSaveChip::None, TvType::Ntsc),
        ),
        Err(ModProfileError::Setting { .. })
    ));

    // 4. Surplus permission grant rejected.
    let surplus = format!(
        r#"
schema = "fn64.mod-profile.v1"
id = "surplus-perm"
source_sha256 = "{base_sha}"
output_sha256 = "{base_sha}"
[[packages]]
id = "pkg-a"
version = "1.0.0"
dependencies = []
permissions = ["settings.simulation", "memory.read"]
patches = []
settings = [{{ key = "controller-pak", kind = "bool", value = true }}]
memory_rules = []
"#
    );
    assert!(matches!(
        resolve_mod_profile_with(
            parse_manifest_bytes(surplus.as_bytes()).unwrap(),
            tmp.path(),
            &rom_path,
            Path::new("profile.toml"),
            source,
            &outer_paths,
            RenderBackendKind::Wgpu,
            synthetic_discover(CartridgeSaveChip::None, TvType::Ntsc),
        ),
        Err(ModProfileError::PermissionMismatch { .. })
    ));
}

#[test]
fn golden_tokens_for_save_chip_tv_and_setting_scope_produce_distinct_sim_policies() {
    assert_eq!(save_chip_token(CartridgeSaveChip::None), "none");
    assert_eq!(save_chip_token(CartridgeSaveChip::Eeprom4k), "eeprom4k");
    assert_eq!(save_chip_token(CartridgeSaveChip::Eeprom16k), "eeprom16k");
    assert_eq!(save_chip_token(CartridgeSaveChip::SramBanked), "sram");
    assert_eq!(save_chip_token(CartridgeSaveChip::FlashRam), "flash");

    assert_eq!(tv_type_token(TvType::Ntsc), "ntsc");
    assert_eq!(tv_type_token(TvType::Pal), "pal");
    assert_eq!(tv_type_token(TvType::Mpal), "mpal");

    assert_eq!(setting_scope_token(SettingScope::Simulation), "simulation");
    assert_eq!(setting_scope_token(SettingScope::Presentation), "presentation");

    // Distinct save chips and TV standards yield distinct S values.
    let b = SourceRomDigest::from_bytes([0x11; 32]);
    let d = DerivedRomDigest::from_bytes([0x22; 32]);
    let title_dig = [0x33; 32];
    let mut seen = std::collections::BTreeSet::new();
    for chip in [
        CartridgeSaveChip::None,
        CartridgeSaveChip::Eeprom4k,
        CartridgeSaveChip::Eeprom16k,
        CartridgeSaveChip::SramBanked,
        CartridgeSaveChip::FlashRam,
    ] {
        for tv in [TvType::Ntsc, TvType::Pal, TvType::Mpal] {
            let s = compute_sim_policy_digest(&SimPolicyInput {
                source_sha256: b,
                derived_sha256: d,
                patch_tuples: &[],
                active_title_simulation_digest: title_dig,
                active_m1_rules_digest: None,
                save_chip: chip,
                tv_type: tv,
            });
            assert!(seen.insert(s), "collision for {chip:?}/{tv:?}");
        }
    }
    assert_eq!(seen.len(), 15);
}

#[cfg(unix)]
#[test]
fn b1_pinned_dir_handles_reject_symlinked_intermediate_directory() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let rom = make_synthetic_z64(0x10);
    let src = normalize_rom_bytes(rom.clone()).unwrap();
    let b_hex = sha256_hex(&src.bytes);
    let (p1, derived) = make_ips_single_byte(&src.bytes, 0x100, 0xAB);
    let d_hex = sha256_hex(&derived);
    let p1_hex = sha256_hex(&p1);

    let real_patches = outside.path().join("real-patches");
    fs::create_dir_all(&real_patches).unwrap();
    fs::write(real_patches.join("step1.ips"), &p1).unwrap();

    // Symlinked intermediate directory inside manifest root pointing outside.
    symlink(&real_patches, tmp.path().join("patches")).unwrap();

    let manifest_text = format!(
        r#"
schema = "fn64.mod-profile.v1"
id = "sym-intermediate"
source_sha256 = "{b_hex}"
output_sha256 = "{d_hex}"

[[packages]]
id = "core"
version = "1.0.0"
dependencies = []
permissions = ["image.patch"]
settings = []
memory_rules = []

[[packages.patches]]
path = "patches/step1.ips"
sha256 = "{p1_hex}"
format = "ips"
input_sha256 = "{b_hex}"
output_sha256 = "{d_hex}"
"#
    );
    let manifest = parse_manifest_bytes(manifest_text.as_bytes()).unwrap();
    let outer = ProfilePaths::resolve(Some(&tmp.path().join("outer")));
    let err = resolve_mod_profile_with(
        manifest,
        tmp.path(),
        &tmp.path().join("base.z64"),
        &tmp.path().join("profile.toml"),
        src,
        &outer,
        RenderBackendKind::Wgpu,
        synthetic_discover(CartridgeSaveChip::None, TvType::Ntsc),
    )
    .err()
    .expect("symlinked intermediate directory must be rejected");
    assert!(
        matches!(err, ModProfileError::Manifest(ManifestError::Confinement { .. })),
        "expected ManifestError::Confinement, got {err:?}"
    );
}

#[cfg(unix)]
#[test]
fn b2_child_profile_and_save_lock_reject_symlink_escape_and_missing_folders() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let rom = make_synthetic_z64(0x21);
    let src = normalize_rom_bytes(rom).unwrap();
    let b_hex = sha256_hex(&src.bytes);
    let manifest_text = format!(
        r#"
schema = "fn64.mod-profile.v1"
id = "child-confine"
source_sha256 = "{b_hex}"
output_sha256 = "{b_hex}"

[[packages]]
id = "cfg"
version = "1.0.0"
dependencies = []
permissions = ["settings.simulation"]
patches = []
memory_rules = []

[[packages.settings]]
key = "controller-pak"
kind = "bool"
value = true
"#
    );
    let manifest = parse_manifest_bytes(manifest_text.as_bytes()).unwrap();
    let outer = ProfilePaths::resolve(Some(&tmp.path().join("outer")));
    fs::create_dir_all(outer.saves_dir()).unwrap();
    let resolved = resolve_mod_profile_with(
        manifest,
        tmp.path(),
        &tmp.path().join("base.z64"),
        &tmp.path().join("profile.toml"),
        src,
        &outer,
        RenderBackendKind::Wgpu,
        synthetic_discover(CartridgeSaveChip::SramBanked, TvType::Ntsc),
    )
    .unwrap();

    record_receipt_approval(&outer, resolved.receipt_sha256, &resolved.canonical_receipt_bytes)
        .unwrap();
    materialize_approved_child_profile(&resolved, &outer).unwrap();

    let child_root = &resolved.child_profile_root;
    let d_hex = resolved.derived_sha256.to_hex();
    let child_saves = resolved.child_profile_paths.saves_dir();
    let child_save_file = child_saves.join(format!("{d_hex}.sav"));

    // 1. Symlinked child `<D>.sav` pointing to outer save must be rejected by
    //    materialize_approved_child_profile, SaveLock::acquire_confined, AND
    //    CartridgeFile::open_confined.
    let outer_save = outer.saves_dir().join(format!("{d_hex}.sav"));
    fs::write(&outer_save, vec![0xAA; 32 * 1024]).unwrap();
    symlink(&outer_save, &child_save_file).unwrap();

    assert!(matches!(
        materialize_approved_child_profile(&resolved, &outer),
        Err(ModProfileError::CorruptStoredArtifact { .. })
    ));
    assert!(crate::save_lock::SaveLock::acquire_confined(child_root, &child_save_file).is_err());
    assert!(crate::cartridge_file::CartridgeFile::open_confined(
        child_root,
        &child_save_file,
        fn64_runtime::SaveType::SramBanked
    )
    .is_err());
    fs::remove_file(&child_save_file).unwrap();

    // 2. Replacing existing child `saves/` with a symlink to outer `saves/` must fail closed.
    fs::remove_dir_all(child_saves).unwrap();
    symlink(outer.saves_dir(), child_saves).unwrap();
    assert!(matches!(
        materialize_approved_child_profile(&resolved, &outer),
        Err(ModProfileError::CorruptStoredArtifact { .. })
    ));
    assert!(crate::save_lock::SaveLock::acquire_confined(child_root, &child_save_file).is_err());
    fs::remove_file(child_saves).unwrap();

    // 3. Existing child profile with missing `saves/` must NOT silently recreate it.
    assert!(matches!(
        materialize_approved_child_profile(&resolved, &outer),
        Err(ModProfileError::CorruptStoredArtifact { .. })
    ));
    assert!(!child_saves.exists());
    fs::create_dir_all(child_saves).unwrap();

    // 4. Existing child profile with deleted `receipt.bin` must fail closed.
    fs::remove_file(child_root.join("receipt.bin")).unwrap();
    assert!(matches!(
        materialize_approved_child_profile(&resolved, &outer),
        Err(ModProfileError::CorruptStoredArtifact { .. })
    ));
}

#[cfg(unix)]
#[test]
fn b2_relative_profile_dir_confined_save_lock_and_cartridge_file_roundtrip_and_undo_symlink_rejection()
{
    use fn64_runtime::SaveStorage as _;
    use std::os::unix::fs::symlink;

    // Create a unique relative profile directory under cwd's temp parent using
    // a relative path (like `--profile-dir ./rel_prof`) to catch any mismatch
    // between canonicalized `SaveLock::save()` and relative `child_profile_root`.
    let cwd = std::env::current_dir().unwrap();
    let rel_name = format!(
        ".tmp_m2_rel_prof_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let rel_outer_root = PathBuf::from(&rel_name);
    let abs_outer_root = cwd.join(&rel_outer_root);
    struct CleanDir(PathBuf);
    impl Drop for CleanDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = CleanDir(abs_outer_root.clone());

    let rom = make_synthetic_z64(0x29);
    let src = normalize_rom_bytes(rom).unwrap();
    let b_hex = sha_hex(&src.bytes);
    let manifest_text = format!(
        r#"
schema = "fn64.mod-profile.v1"
id = "rel-profile-test"
source_sha256 = "{b_hex}"
output_sha256 = "{b_hex}"

[[packages]]
id = "cfg"
version = "1.0.0"
dependencies = []
permissions = ["settings.simulation"]
patches = []
memory_rules = []

[[packages.settings]]
key = "controller-pak"
kind = "bool"
value = false
"#
    );
    fs::create_dir_all(&abs_outer_root).unwrap();
    let manifest = parse_manifest_bytes(manifest_text.as_bytes()).unwrap();
    let outer = ProfilePaths::resolve(Some(&rel_outer_root));
    assert!(outer.saves_dir().is_relative(), "outer profile must be relative");

    let resolved = resolve_mod_profile_with(
        manifest,
        &abs_outer_root,
        &abs_outer_root.join("base.z64"),
        &abs_outer_root.join("profile.toml"),
        src,
        &outer,
        RenderBackendKind::Wgpu,
        synthetic_discover(CartridgeSaveChip::SramBanked, TvType::Ntsc),
    )
    .unwrap();
    assert!(
        resolved.child_profile_root.is_relative(),
        "child_profile_root must stay relative under relative --profile-dir"
    );

    record_receipt_approval(&outer, resolved.receipt_sha256, &resolved.canonical_receipt_bytes)
        .unwrap();
    materialize_approved_child_profile(&resolved, &outer).unwrap();

    let d_hex = resolved.derived_sha256.to_hex();
    let save_path = resolved
        .child_profile_paths
        .saves_dir()
        .join(format!("{d_hex}.sav"));

    // Acquire confined lock on the relative path -> returns canonical absolute `lock.save()`,
    // then open CartridgeFile::open_confined with relative `child_profile_root` and `lock.save()`!
    let lock = crate::save_lock::SaveLock::acquire_confined(
        &resolved.child_profile_root,
        &save_path,
    )
    .expect("confined save lock must work with relative --profile-dir");
    let mut cart = crate::cartridge_file::CartridgeFile::open_confined(
        &resolved.child_profile_root,
        lock.save(),
        fn64_runtime::SaveType::SramBanked,
    )
    .expect("CartridgeFile::open_confined must accept canonical lock.save() with relative child_profile_root");
    cart.write_from(0, &[0xDE, 0xAD, 0xBE, 0xEF]);
    cart.flush().unwrap();
    drop(cart);
    drop(lock);

    // Reopen and verify persisted bytes strictly inside child `saves/<D>.sav`.
    let persisted = fs::read(&save_path).unwrap();
    assert_eq!(&persisted[..4], &[0xDE, 0xAD, 0xBE, 0xEF]);

    // Symlinked `states/<D>/undo` must be rejected by `materialize_approved_child_profile`!
    let undo_dir = resolved
        .child_profile_paths
        .states_dir()
        .join(&d_hex)
        .join("undo");
    let escape = abs_outer_root.join("escape_undo");
    fs::create_dir_all(&escape).unwrap();
    fs::remove_dir_all(&undo_dir).unwrap();
    symlink(&escape, &undo_dir).unwrap();
    assert!(
        matches!(
            materialize_approved_child_profile(&resolved, &outer),
            Err(ModProfileError::CorruptStoredArtifact { .. })
        ),
        "symlinked states/<D>/undo must fail closed in materialize_approved_child_profile"
    );
}

#[cfg(unix)]
#[test]
fn b3_approval_checks_opened_handle_permissions_and_rejects_permissive_mode() {
    use std::os::unix::fs::PermissionsExt as _;

    let tmp = tempfile::tempdir().unwrap();
    let outer = ProfilePaths::resolve(Some(&tmp.path().join("outer")));
    let receipt = ProfileReceiptDigest::from_bytes([0xAB; 32]);
    let mut canonical = Vec::new();
    canonical.extend_from_slice(b"fn64.mod.receipt.v1\0");
    canonical.extend_from_slice(b"payload");
    let recomputed = recompute_receipt_digest(&canonical).unwrap();

    let path = record_receipt_approval(&outer, recomputed, &canonical).unwrap();
    assert!(check_receipt_approved(&outer, recomputed, &canonical).unwrap());

    // Widening file permissions to 0644 must fail closed on opened fstat handle.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(matches!(
        check_receipt_approved(&outer, recomputed, &canonical),
        Err(ModProfileError::CorruptStoredArtifact { .. })
    ));

    // Restoring file mode 0600 but widening approvals dir to 0755 must also fail closed.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(path.parent().unwrap(), fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(
        check_receipt_approved(&outer, recomputed, &canonical),
        Err(ModProfileError::CorruptStoredArtifact { .. })
    ));
    let _ = receipt;
}

#[test]
fn b4_resolve_and_runtime_boot_agree_on_controller_pak_default_and_sim_digest() {
    use crate::title::{LinkedTitlePlugin, TitleSettingsState};

    let tmp = tempfile::tempdir().unwrap();
    let rom = make_synthetic_z64(0x33);
    let src = normalize_rom_bytes(rom).unwrap();
    let b_hex = sha256_hex(&src.bytes);
    let outer = ProfilePaths::resolve(Some(&tmp.path().join("outer")));

    for chip in [CartridgeSaveChip::None, CartridgeSaveChip::SramBanked] {
        // Profile touching only a read-only watch rule (no explicit controller-pak override),
        // exercising the default accessory policy in both resolve and runtime boot.
        let rules_text = "version = 1\ngroup-id = \"w\"\nlabel = \"w\"\n[[rules]]\nrule-id = \"w0\"\nsequence-number = 1\naddress = \"0x80100000\"\nwidth = \"u8\"\naction = \"watch\"\n";
        fs::write(tmp.path().join("w.toml"), rules_text).unwrap();
        let r_sha = sha256_hex(rules_text.as_bytes());
        let manifest_text = format!(
            r#"
schema = "fn64.mod-profile.v1"
id = "b4-default-check"
source_sha256 = "{b_hex}"
output_sha256 = "{b_hex}"

[[packages]]
id = "watch-pkg"
version = "1.0.0"
dependencies = []
permissions = ["memory.read"]
patches = []
settings = []

[[packages.memory_rules]]
path = "w.toml"
sha256 = "{r_sha}"
format = "toml"
target_sha256 = "{b_hex}"
"#
        );
        let manifest = parse_manifest_bytes(manifest_text.as_bytes()).unwrap();
        let resolved = resolve_mod_profile_with(
            manifest,
            tmp.path(),
            &tmp.path().join("base.z64"),
            &tmp.path().join("profile.toml"),
            src.clone(),
            &outer,
            RenderBackendKind::Wgpu,
            move |_derived| {
                Ok(DiscoveredDerivedRom {
                    save_chip: chip,
                    tv_type: TvType::Ntsc,
                    setting_decls: super::resolve::runtime_derived_setting_decls(chip),
                    #[cfg(fn64_runtime_rom)]
                    prepared_rom: None,
                })
            },
        )
        .unwrap();

        // Simulate `Shell::boot_inner`'s plugin + TitleSettingsState construction.
        let title_manifest = fn64_boot_harness::TitleManifest {
            title: "runtime-mod-profile",
            normalized_rom_sha256:
                "0000000000000000000000000000000000000000000000000000000000000000",
            boot_context_sha256: None,
            video_profile_id: None,
            save_chip: chip,
            cart_handle_vram: None,
            resident_sections: None,
            tv_standard: TvType::Ntsc,
            port_count: 4,
            accepted_inputs: &[],
        };
        let leaked_manifest: &'static fn64_boot_harness::TitleManifest =
            Box::leak(Box::new(title_manifest));
        let mut plugin = LinkedTitlePlugin::new(leaked_manifest);
        if mod_profile_controller_pak_default(chip) {
            plugin = plugin.with_controller_pak_by_default();
        }
        let raw_map = resolved.title_settings_toml_map();
        let state = TitleSettingsState::new(Box::new(plugin), Some(&raw_map), b_hex.clone());
        assert_eq!(
            state.effective("controller-pak"),
            Some(SettingValue::Bool(chip == CartridgeSaveChip::None)),
            "chip={chip:?}"
        );
        assert_eq!(
            state.simulation_digest(),
            resolved.active_title_simulation_digest,
            "resolved S title digest must match booted TitleSettingsState for chip={chip:?}"
        );
    }
}

#[test]
fn b6_pack_preflight_rejects_oversized_png_dimensions_before_full_decode() {
    let tmp = tempfile::tempdir().unwrap();
    let rom = make_synthetic_z64(0x44);
    let src = normalize_rom_bytes(rom).unwrap();
    let b_hex = sha256_hex(&src.bytes);
    let pack_dir = tmp.path().join("pack");
    fs::create_dir_all(&pack_dir).unwrap();

    // Craft minimal 33-byte PNG header declaring 4096x4096 (each full mip chain
    // is ~89.4 MiB decoded) repeated 7 times (> 512 MiB cumulative budget) with
    // NO valid IDAT payload: header preflight must hit the 512 MiB cap before
    // decode_png rejects the missing IDAT!
    let mut hdr_png = Vec::new();
    hdr_png.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    hdr_png.extend_from_slice(&13u32.to_be_bytes());
    hdr_png.extend_from_slice(b"IHDR");
    hdr_png.extend_from_slice(&4096u32.to_be_bytes());
    hdr_png.extend_from_slice(&4096u32.to_be_bytes());
    hdr_png.extend_from_slice(&[8, 6, 0, 0, 0]);
    hdr_png.extend_from_slice(&[0u8; 4]); // dummy CRC

    // Even a single truncated 4096x4096 PNG with no IDAT fails decode_png,
    // whereas 8x1 PNG with 5000x1 dimensions fails preflight immediately.
    let mut huge_hdr = hdr_png.clone();
    huge_hdr[16..20].copy_from_slice(&5000u32.to_be_bytes());
    let name = format!("{:032x}.png", 1u128);
    fs::write(pack_dir.join(&name), &huge_hdr).unwrap();

    let manifest_text = format!(
        r#"
schema = "fn64.mod-profile.v1"
id = "b6-preflight"
source_sha256 = "{b_hex}"
output_sha256 = "{b_hex}"

[[packages]]
id = "tex"
version = "1.0.0"
dependencies = []
permissions = ["textures.present"]
patches = []
settings = []
memory_rules = []

[packages.texture_pack]
path = "pack"
tree_sha256 = "{b_hex}"
target_sha256 = "{b_hex}"
"#
    );
    let manifest = parse_manifest_bytes(manifest_text.as_bytes()).unwrap();
    let outer = ProfilePaths::resolve(Some(&tmp.path().join("outer")));
    let err = resolve_mod_profile_with(
        manifest,
        tmp.path(),
        &tmp.path().join("base.z64"),
        &tmp.path().join("profile.toml"),
        src,
        &outer,
        RenderBackendKind::Wgpu,
        synthetic_discover(CartridgeSaveChip::None, TvType::Ntsc),
    )
    .err()
    .expect("oversized PNG header must be rejected at preflight");
    let msg = err.to_string();
    assert!(msg.contains("exceed limit"), "{msg}");
}

#[test]
fn b8_adding_watch_rule_before_enabled_writer_keeps_sim_policy_s_bit_identical() {
    let tmp = tempfile::tempdir().unwrap();
    let rom = make_synthetic_z64(0x55);
    let src = normalize_rom_bytes(rom).unwrap();
    let b_hex = sha256_hex(&src.bytes);
    let outer = ProfilePaths::resolve(Some(&tmp.path().join("outer")));

    let rules_only_writer = r#"
version = 1
group-id = "wr"
label = "wr"

[[rules]]
rule-id = "freeze-1"
sequence-number = 10
address = "0x80100000"
width = "u16"
action = "freeze"
value = "0x1234"
"#;
    let rules_with_preceding_watch = r#"
version = 1
group-id = "wr"
label = "wr"

[[rules]]
rule-id = "watch-0"
sequence-number = 1
address = "0x80100004"
width = "u8"
action = "watch"

[[rules]]
rule-id = "freeze-1"
sequence-number = 10
address = "0x80100000"
width = "u16"
action = "freeze"
value = "0x1234"
"#;

    let run_with = |file_name: &str, body: &str| {
        fs::write(tmp.path().join(file_name), body).unwrap();
        let sha = sha256_hex(body.as_bytes());
        let manifest_text = format!(
            r#"
schema = "fn64.mod-profile.v1"
id = "b8-watch-stability"
source_sha256 = "{b_hex}"
output_sha256 = "{b_hex}"

[[packages]]
id = "rules-pkg"
version = "1.0.0"
dependencies = []
permissions = ["memory.read", "memory.write"]
patches = []
settings = []

[[packages.memory_rules]]
path = "{file_name}"
sha256 = "{sha}"
format = "toml"
target_sha256 = "{b_hex}"
"#
        );
        let manifest = parse_manifest_bytes(manifest_text.as_bytes()).unwrap();
        resolve_mod_profile_with(
            manifest,
            tmp.path(),
            &tmp.path().join("base.z64"),
            &tmp.path().join("profile.toml"),
            src.clone(),
            &outer,
            RenderBackendKind::Wgpu,
            synthetic_discover(CartridgeSaveChip::None, TvType::Ntsc),
        )
        .unwrap()
    };

    let res_without_watch = run_with("r1.toml", rules_only_writer);
    let res_with_watch = run_with("r2.toml", rules_with_preceding_watch);

    assert_eq!(
        res_without_watch.expected_m1_rules_digest, res_with_watch.expected_m1_rules_digest,
        "watch-only edit must not alter M1 simulation rules digest"
    );
    assert_eq!(
        res_without_watch.sim_policy_sha256, res_with_watch.sim_policy_sha256,
        "watch-only edit before an enabled writer must keep S bit-identical"
    );
    assert_ne!(
        res_without_watch.receipt_sha256, res_with_watch.receipt_sha256,
        "R must still change when rule file bytes change"
    );
}

#[test]
fn polish_docs_example_parses_and_preview_exposes_ordered_patch_receipts() {
    // Polish 11: verify the TOML example in docs/MOD-PROFILES.md parses cleanly.
    let doc_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/MOD-PROFILES.md");
    let doc = fs::read_to_string(&doc_path).expect("docs/MOD-PROFILES.md readable");
    let start = doc
        .find("```toml\nschema = \"fn64.mod-profile.v1\"")
        .expect("doc example fence start");
    let body_start = start + "```toml\n".len();
    let body_end = body_start
        + doc[body_start..]
            .find("\n```")
            .expect("doc example fence end");
    let example_toml = &doc[body_start..body_end];
    let parsed = parse_manifest_bytes(example_toml.as_bytes())
        .expect("docs/MOD-PROFILES.md example must parse under closed fn64.mod-profile.v1 schema");
    assert_eq!(parsed.id.as_str(), "synthetic-example");
    assert_eq!(parsed.packages.len(), 1);

    // Polish 13: preview exposes ordered individual patch receipts.
    let tmp = tempfile::tempdir().unwrap();
    let rom = make_synthetic_z64(0x66);
    let src = normalize_rom_bytes(rom).unwrap();
    let b_hex = sha256_hex(&src.bytes);
    let (p1, img1) = make_ips_single_byte(&src.bytes, 0x100, 0x11);
    let (p2, img2) = make_ips_single_byte(&img1, 0x104, 0x22);
    let img1_hex = sha256_hex(&img1);
    let img2_hex = sha256_hex(&img2);
    let p1_hex = sha256_hex(&p1);
    let p2_hex = sha256_hex(&p2);
    fs::write(tmp.path().join("p1.ips"), &p1).unwrap();
    fs::write(tmp.path().join("p2.ips"), &p2).unwrap();

    let manifest_text = format!(
        r#"
schema = "fn64.mod-profile.v1"
id = "preview-patches"
source_sha256 = "{b_hex}"
output_sha256 = "{img2_hex}"

[[packages]]
id = "stack"
version = "1.0.0"
dependencies = []
permissions = ["image.patch"]
settings = []
memory_rules = []

[[packages.patches]]
path = "p1.ips"
sha256 = "{p1_hex}"
format = "ips"
input_sha256 = "{b_hex}"
output_sha256 = "{img1_hex}"

[[packages.patches]]
path = "p2.ips"
sha256 = "{p2_hex}"
format = "ips"
input_sha256 = "{img1_hex}"
output_sha256 = "{img2_hex}"
"#
    );
    let manifest = parse_manifest_bytes(manifest_text.as_bytes()).unwrap();
    let outer = ProfilePaths::resolve(Some(&tmp.path().join("outer")));
    let resolved = resolve_mod_profile_with(
        manifest,
        tmp.path(),
        &tmp.path().join("base.z64"),
        &tmp.path().join("profile.toml"),
        src,
        &outer,
        RenderBackendKind::Wgpu,
        synthetic_discover(CartridgeSaveChip::None, TvType::Ntsc),
    )
    .unwrap();

    let pkg_prev = &resolved.preview.packages[0];
    assert_eq!(pkg_prev.patches.len(), 2);
    assert_eq!(pkg_prev.patches[0].step_index, 0);
    assert_eq!(pkg_prev.patches[0].path, "p1.ips");
    assert_eq!(pkg_prev.patches[1].step_index, 1);
    assert_eq!(pkg_prev.patches[1].path, "p2.ips");
    let summary = resolved.preview.format_cli_summary();
    assert!(summary.contains("step 1 [ips] p1.ips"), "{summary}");
    assert!(summary.contains("step 2 [ips] p2.ips"), "{summary}");
}

/// Minimal valid `fn64_v1` WASM module exporting `on_event(i32,i64,i64)->i32`
/// that increments `state[0]` via `get`/`put` and returns 0.
fn synthetic_counter_wasm() -> Vec<u8> {
    fn sec(id: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![id, payload.len() as u8];
        out.extend_from_slice(payload);
        out
    }
    let mut wasm = vec![0x00, 0x61, 0x73, 0x6D, 0x01, 0x00, 0x00, 0x00];
    // Type section: 0=(i32)->i32, 1=(i32,i32)->(), 2=(i32,i64,i64)->i32
    wasm.extend(sec(
        1,
        &[
            0x03,
            0x60, 0x01, 0x7F, 0x01, 0x7F,
            0x60, 0x02, 0x7F, 0x7F, 0x00,
            0x60, 0x03, 0x7F, 0x7E, 0x7E, 0x01, 0x7F,
        ],
    ));
    // Import section: fn64_v1.get (type 0), fn64_v1.put (type 1)
    wasm.extend(sec(
        2,
        &[
            0x02,
            0x07, b'f', b'n', b'6', b'4', b'_', b'v', b'1', 0x03, b'g', b'e', b't', 0x00, 0x00,
            0x07, b'f', b'n', b'6', b'4', b'_', b'v', b'1', 0x03, b'p', b'u', b't', 0x00, 0x01,
        ],
    ));
    // Function section: func 2 has type 2
    wasm.extend(sec(3, &[0x01, 0x02]));
    // Export section: "on_event" -> func 2
    wasm.extend(sec(
        7,
        &[0x01, 0x08, b'o', b'n', b'_', b'e', b'v', b'e', b'n', b't', 0x00, 0x02],
    ));
    // Code section: local 3 = get(0) + 1; put(0, local 3); return 0
    let body: &[u8] = &[
        0x01, 0x01, 0x7F, // 1 local i32 (index 3)
        0x41, 0x00, 0x10, 0x00, // get(0)
        0x41, 0x01, 0x6A, // + 1
        0x21, 0x03, // local.set 3
        0x41, 0x00, 0x20, 0x03, 0x10, 0x01, // put(0, local 3)
        0x41, 0x00, // return 0
        0x0B, // end
    ];
    let mut code_sec = vec![0x01, body.len() as u8];
    code_sec.extend_from_slice(body);
    wasm.extend(sec(10, &code_sec));
    wasm
}

#[test]
fn m4_v1_rejects_extension_and_v2_validates_schema_invariants() {
    let rom = make_synthetic_z64(0x61);
    let src = normalize_rom_bytes(rom).unwrap();
    let b_hex = sha256_hex(&src.bytes);
    let wasm = synthetic_counter_wasm();
    let w_hex = sha256_hex(&wasm);

    // 1. v1 strictly rejects `extension` field.
    let v1_with_ext = format!(
        r#"
schema = "fn64.mod-profile.v1"
id = "v1-bad"
source_sha256 = "{b_hex}"
output_sha256 = "{b_hex}"

[[packages]]
id = "ext"
version = "1.0.0"
dependencies = []
permissions = ["event.vi"]
patches = []
settings = []
memory_rules = []

[packages.extension]
abi = "fn64.ext.v1"
path = "mod.wasm"
sha256 = "{w_hex}"
target_sha256 = "{b_hex}"
events = ["vi"]
cells = []
effects = []
"#
    );
    assert!(
        parse_manifest_bytes(v1_with_ext.as_bytes()).is_err(),
        "v1 must reject extension block"
    );

    // 2. v1 strictly rejects v2 permission tokens even without an extension block.
    let v1_with_v2_perm = format!(
        r#"
schema = "fn64.mod-profile.v1"
id = "v1-bad-perm"
source_sha256 = "{b_hex}"
output_sha256 = "{b_hex}"

[[packages]]
id = "ext"
version = "1.0.0"
dependencies = []
permissions = ["event.vi"]
patches = []
settings = [{{ key = "controller-pak", kind = "bool", value = true }}]
memory_rules = []
"#
    );
    assert!(
        parse_manifest_bytes(v1_with_v2_perm.as_bytes()).is_err(),
        "v1 must reject v2 permission tokens"
    );

    // 3. v2 rejects unsorted events (`["poll", "vi"]`).
    let v2_unsorted = format!(
        r#"
schema = "fn64.mod-profile.v2"
id = "v2-unsorted"
source_sha256 = "{b_hex}"
output_sha256 = "{b_hex}"

[[packages]]
id = "ext"
version = "1.0.0"
dependencies = []
permissions = ["event.vi", "event.poll"]
patches = []
settings = []
memory_rules = []

[packages.extension]
abi = "fn64.ext.v1"
path = "mod.wasm"
sha256 = "{w_hex}"
target_sha256 = "{b_hex}"
events = ["poll", "vi"]
cells = []
effects = []
"#
    );
    assert!(parse_manifest_bytes(v2_unsorted.as_bytes()).is_err());

    // 4. v2 rejects effects without `vi` event.
    let v2_poll_effect = format!(
        r#"
schema = "fn64.mod-profile.v2"
id = "v2-poll-effect"
source_sha256 = "{b_hex}"
output_sha256 = "{b_hex}"

[[packages]]
id = "ext"
version = "1.0.0"
dependencies = []
permissions = ["event.poll", "snapshot.cells", "effect.write"]
patches = []
settings = []
memory_rules = []

[packages.extension]
abi = "fn64.ext.v1"
path = "mod.wasm"
sha256 = "{w_hex}"
target_sha256 = "{b_hex}"
events = ["poll"]
cells = [{{ id = 0, address = 2148532224, width = "u16" }}]
effects = [{{ id = 0, cell = 0, action = "write-once" }}]
"#
    );
    assert!(parse_manifest_bytes(v2_poll_effect.as_bytes()).is_err());

    // 5. v2 rejects MMIO cell addresses before normalization.
    let v2_mmio = format!(
        r#"
schema = "fn64.mod-profile.v2"
id = "v2-mmio"
source_sha256 = "{b_hex}"
output_sha256 = "{b_hex}"

[[packages]]
id = "ext"
version = "1.0.0"
dependencies = []
permissions = ["event.vi", "snapshot.cells"]
patches = []
settings = []
memory_rules = []

[packages.extension]
abi = "fn64.ext.v1"
path = "mod.wasm"
sha256 = "{w_hex}"
target_sha256 = "{b_hex}"
events = ["vi"]
cells = [{{ id = 0, address = 2755657728, width = "u16" }}]
effects = []
"#
    );
    assert!(parse_manifest_bytes(v2_mmio.as_bytes()).is_err());

    // 6. Valid v2 event-only manifest parses cleanly.
    let v2_valid = format!(
        r#"
schema = "fn64.mod-profile.v2"
id = "v2-valid"
source_sha256 = "{b_hex}"
output_sha256 = "{b_hex}"

[[packages]]
id = "ext"
version = "1.0.0"
dependencies = []
permissions = ["event.vi"]
patches = []
settings = []
memory_rules = []

[packages.extension]
abi = "fn64.ext.v1"
path = "mod.wasm"
sha256 = "{w_hex}"
target_sha256 = "{b_hex}"
events = ["vi"]
cells = []
effects = []
"#
    );
    let parsed = parse_manifest_bytes(v2_valid.as_bytes()).expect("valid v2 manifest parses");
    assert_eq!(parsed.schema, super::MOD_PROFILE_SCHEMA_V2);
    assert!(parsed.packages[0].extension.is_some());
}

#[test]
fn m4_v2_resolution_honors_feature_gate_receipt_binding_and_execution() {
    let tmp = tempfile::tempdir().unwrap();
    let rom = make_synthetic_z64(0x62);
    let src = normalize_rom_bytes(rom).unwrap();
    let b_hex = sha256_hex(&src.bytes);
    let wasm = synthetic_counter_wasm();
    let w_hex = sha256_hex(&wasm);
    fs::write(tmp.path().join("mod.wasm"), &wasm).unwrap();

    let v2_manifest_text = format!(
        r#"
schema = "fn64.mod-profile.v2"
id = "v2-counter"
source_sha256 = "{b_hex}"
output_sha256 = "{b_hex}"

[[packages]]
id = "counter-pkg"
version = "1.0.0"
dependencies = []
permissions = ["event.vi"]
patches = []
settings = []
memory_rules = []

[packages.extension]
abi = "fn64.ext.v1"
path = "mod.wasm"
sha256 = "{w_hex}"
target_sha256 = "{b_hex}"
events = ["vi"]
cells = []
effects = []
"#
    );
    let manifest = parse_manifest_bytes(v2_manifest_text.as_bytes()).unwrap();
    let outer = ProfilePaths::resolve(Some(&tmp.path().join("outer")));
    let result = resolve_mod_profile_with(
        manifest,
        tmp.path(),
        &tmp.path().join("base.z64"),
        &tmp.path().join("profile.toml"),
        src.clone(),
        &outer,
        RenderBackendKind::Wgpu,
        synthetic_discover(CartridgeSaveChip::None, TvType::Ntsc),
    );

    #[cfg(not(feature = "wasm-extensions"))]
    {
        assert!(matches!(
            result,
            Err(ModProfileError::WasmExtensionsFeatureDisabled)
        ));
    }

    #[cfg(feature = "wasm-extensions")]
    {
        let mut resolved = result.expect("v2 profile resolves when wasm-extensions is enabled");
        assert!(resolved.extension_digest.is_some());
        assert!(resolved
            .canonical_receipt_bytes
            .starts_with(super::extension::DOMAIN_MOD_RECEIPT_V2));
        assert_eq!(
            recompute_receipt_digest(&resolved.canonical_receipt_bytes),
            Some(resolved.receipt_sha256)
        );
        let summary = resolved.preview.format_cli_summary();
        assert!(summary.contains("Extension  : owner=counter-pkg"), "{summary}");
        assert!(summary.contains("fuel=50000/event"), "{summary}");

        // Approve, materialize, install adapter into fn64-abi, and step 2 VI boundaries.
        record_receipt_approval(
            &outer,
            resolved.receipt_sha256,
            &resolved.canonical_receipt_bytes,
        )
        .unwrap();
        let _ = materialize_approved_child_profile(&resolved, &outer).unwrap();

        fn64_abi::extension::clear_extension();
        let ext = resolved.extension.take().expect("resolved extension");
        let (driver_cfg, adapter) = ext.into_runtime_parts();
        fn64_abi::extension::install_extension(driver_cfg, adapter).unwrap();
        fn64_abi::extension::try_execute_on_vi_boundary(fn64_runtime::EmulatedInstant::new(
            1_562_500,
        ))
        .unwrap();
        fn64_abi::extension::try_execute_on_vi_boundary(fn64_runtime::EmulatedInstant::new(
            3_125_000,
        ))
        .unwrap();
        let cp = fn64_abi::extension::current_checkpoint().unwrap();
        assert_eq!(cp.vi_ordinal, 2);
        assert_eq!(cp.state_words[0], 2);
        fn64_abi::extension::clear_extension();

        // Confirm cell-bearing v2 profile refuses unconfirmed ranges and
        // succeeds when host-confirmed data ranges cover every declared cell.
        let v2_with_cell = format!(
            r#"
schema = "fn64.mod-profile.v2"
id = "v2-cell-check"
source_sha256 = "{b_hex}"
output_sha256 = "{b_hex}"

[[packages]]
id = "counter-pkg"
version = "1.0.0"
dependencies = []
permissions = ["event.vi", "snapshot.cells"]
patches = []
settings = []
memory_rules = []

[packages.extension]
abi = "fn64.ext.v1"
path = "mod.wasm"
sha256 = "{w_hex}"
target_sha256 = "{b_hex}"
events = ["vi"]
cells = [{{ id = 0, address = 2148532224, width = "u16" }}]
effects = []
"#
        );
        let m_cell = parse_manifest_bytes(v2_with_cell.as_bytes()).unwrap();
        assert!(
            resolve_mod_profile_with(
                m_cell.clone(),
                tmp.path(),
                &tmp.path().join("base.z64"),
                &tmp.path().join("profile.toml"),
                src.clone(),
                &outer,
                RenderBackendKind::Wgpu,
                synthetic_discover(CartridgeSaveChip::None, TvType::Ntsc),
            )
            .is_err(),
            "cells without host-confirmed data ranges must be refused"
        );
        let range =
            fn64_abi::extension::HostConfirmedDataRange::try_new(0x10_0000, 0x10_1000, "test-data")
                .unwrap();
        let resolved_cell = resolve_mod_profile_with_ranges(
            m_cell.clone(),
            tmp.path(),
            &tmp.path().join("base.z64"),
            &tmp.path().join("profile.toml"),
            src.clone(),
            &outer,
            RenderBackendKind::Wgpu,
            &[range.clone()],
            synthetic_discover(CartridgeSaveChip::None, TvType::Ntsc),
        )
        .expect("cells inside host-confirmed data ranges resolve cleanly");
        assert_ne!(
            resolved_cell.extension_digest, resolved.extension_digest,
            "adding cells + ranges must change E"
        );
        assert_ne!(
            resolved_cell.receipt_sha256, resolved.receipt_sha256,
            "changing E must change v2 R"
        );

        // B3: Unrelated host classifications MUST NOT perturb range_evidence_digest,
        // E, S, or R for either observation-only (no cells -> empty range list) or
        // cell-bearing extensions.
        let unrelated_range =
            fn64_abi::extension::HostConfirmedDataRange::try_new(0x20_0000, 0x20_1000, "other")
                .unwrap();

        let obs_manifest = parse_manifest_bytes(v2_manifest_text.as_bytes()).unwrap();
        let obs_with_unrelated = resolve_mod_profile_with_ranges(
            obs_manifest,
            tmp.path(),
            &tmp.path().join("base.z64"),
            &tmp.path().join("profile.toml"),
            src.clone(),
            &outer,
            RenderBackendKind::Wgpu,
            &[range.clone(), unrelated_range.clone()],
            synthetic_discover(CartridgeSaveChip::None, TvType::Ntsc),
        )
        .expect("observation-only module resolves with extra host ranges");
        let empty_ranges_digest =
            fn64_abi::extension::compute_extension_ranges_digest(&[]).unwrap();
        assert_eq!(
            obs_with_unrelated
                .extension
                .as_ref()
                .unwrap()
                .range_evidence_digest,
            empty_ranges_digest,
            "observation-only module without cells must hash an empty range list"
        );
        assert!(
            obs_with_unrelated
                .extension
                .as_ref()
                .unwrap()
                .driver_config
                .confirmed_data_ranges
                .is_empty()
        );
        assert_eq!(obs_with_unrelated.extension_digest, resolved.extension_digest);
        assert_eq!(obs_with_unrelated.sim_policy_sha256, resolved.sim_policy_sha256);
        assert_eq!(obs_with_unrelated.receipt_sha256, resolved.receipt_sha256);

        let cell_with_unrelated = resolve_mod_profile_with_ranges(
            m_cell,
            tmp.path(),
            &tmp.path().join("base.z64"),
            &tmp.path().join("profile.toml"),
            src,
            &outer,
            RenderBackendKind::Wgpu,
            &[range.clone(), unrelated_range],
            synthetic_discover(CartridgeSaveChip::None, TvType::Ntsc),
        )
        .expect("cell-bearing module resolves with unrelated host range");
        assert_eq!(
            cell_with_unrelated
                .extension
                .as_ref()
                .unwrap()
                .range_evidence_digest,
            resolved_cell
                .extension
                .as_ref()
                .unwrap()
                .range_evidence_digest,
            "unrelated host classification must not perturb range_evidence_digest"
        );
        assert_eq!(
            cell_with_unrelated
                .extension
                .as_ref()
                .unwrap()
                .driver_config
                .confirmed_data_ranges,
            vec![range]
        );
        assert_eq!(cell_with_unrelated.extension_digest, resolved_cell.extension_digest);
        assert_eq!(
            cell_with_unrelated.sim_policy_sha256,
            resolved_cell.sim_policy_sha256
        );
        assert_eq!(cell_with_unrelated.receipt_sha256, resolved_cell.receipt_sha256);
    }
}
