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
use std::path::Path;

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
