use super::*;
use crate::mod_profile::{compute_pack_tree_digest, PackTreeEntry};
use fn64_render_wgpu::texture_pack::{encode_rgba8_png, TextureHash};

fn manifest() -> String {
    format!(
        r#"schema = "fn64.mod-profile.v1"
id = "example"
source_sha256 = "{h}"
output_sha256 = "{h}"
[[packages]]
id = "settings"
version = "1.0.0"
dependencies = []
permissions = ["settings.simulation"]
settings = [{{ key = "controller-pak", kind = "bool", value = true }}]
patches = []
memory_rules = []
"#,
        h = "0".repeat(64)
    )
}

fn zip(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut bytes = Vec::new();
    archive::write(
        &mut bytes,
        files.iter().map(|(name, data)| Ok((*name, data.to_vec()))),
    )
    .unwrap();
    bytes
}

fn reject(bytes: &[u8], expected: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("sample.fn64mod");
    fs::write(&input, bytes).unwrap();
    let dest = tmp.path().join("installed");
    fs::create_dir(&dest).unwrap();
    fs::write(dest.join("old"), b"original").unwrap();
    let err = install(
        &input,
        Some(&dest),
        true,
        &ProfilePaths::resolve(Some(tmp.path())),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains(expected),
        "expected {expected}, got {err}"
    );
    assert_eq!(fs::read(dest.join("old")).unwrap(), b"original");
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 2);
}

#[test]
fn install_rejects_zip_slip_devices_and_case_collisions() {
    for name in [
        "../escape",
        "/root",
        "a\\b",
        "C:/a",
        "a:ads",
        "a./b",
        "a /b",
        "CON.txt",
        "prn",
        "aux",
        "NUL.ext",
        "com1",
        "lpt9",
    ] {
        reject(&zip(&[(name, b"x")]), "unsafe path");
    }
    for name in ["mod.toml", "MOD.TOML"] {
        reject(&zip(&[(MANIFEST, b"a"), (name, b"b")]), "case-colliding");
    }
    reject(&zip(&[("dir/a", b""), ("DIR/b", b"")]), "case collision");
}

#[test]
fn install_rejects_zip_symlinks_encryption_and_bomb_headers() {
    let data = zip(&[("a", b"x")]);
    let central = 32;
    let mut link = data.clone();
    link[central + 38..central + 42].copy_from_slice(&(0o120777u32 << 16).to_le_bytes());
    reject(&link, "symlink");
    let mut encrypted = data.clone();
    encrypted[central + 8] = 1;
    reject(&encrypted, "encrypted");
    let mut bomb = data.clone();
    bomb[central + 10] = 8;
    bomb[central + 24..central + 28]
        .copy_from_slice(&(LIMITS.max_member_bytes as u32 + 1).to_le_bytes());
    reject(&bomb, "byte limit");
    bomb[central + 24..central + 28].copy_from_slice(&1024u32.to_le_bytes());
    reject(&bomb, "expansion ratio");
    // Raw Deflate for 128 x bytes, declared as just one uncompressed byte.
    let mut forged = zip(&[("a", &[171, 168, 24, 88, 0, 0])]);
    let directory = 37;
    forged[8] = 8;
    forged[22] = 1;
    forged[directory + 10] = 8;
    forged[directory + 24] = 1;
    reject(&forged, "byte limit");
    let mut too_many = data;
    let count = too_many.len() - 14;
    too_many[count..count + 4].copy_from_slice(&[1, 16, 1, 16]);
    reject(&too_many, "record limit");
    let mut stage = Stage::new(&std::env::temp_dir()).unwrap();
    stage.remaining = 3;
    stage.add("one", b"ab").unwrap();
    assert_eq!(stage.limit("two").unwrap(), 1);
    assert!(stage.add("two", b"cd").is_err());
    assert!(!stage.dir.path().join("two").exists());
}

#[test]
fn install_rejects_missing_malformed_extra_and_tampered_digests_before_force() {
    let text = manifest();
    let line = format!("{:x}  mod.toml\n", Sha256::digest(text.as_bytes()));
    reject(&zip(&[(MANIFEST, text.as_bytes())]), CHECKSUMS);
    for bad in [
        "malformed".to_owned(),
        line.repeat(2),
        line.replace("mod.toml", "other"),
        line.replace("  ", " "),
        format!("{line}{}  extra\n", "0".repeat(64)),
    ] {
        reject(
            &zip(&[(MANIFEST, text.as_bytes()), (CHECKSUMS, bad.as_bytes())]),
            CHECKSUMS,
        );
    }
    reject(
        &zip(&[
            (MANIFEST, text.as_bytes()),
            ("README.md", b"x"),
            (CHECKSUMS, line.as_bytes()),
        ]),
        CHECKSUMS,
    );
    let bad = text.replace("settings.simulation", "memory.read");
    reject(
        &zip(&[(MANIFEST, bad.as_bytes()), (CHECKSUMS, line.as_bytes())]),
        CHECKSUMS,
    );
    let forged = format!("{:x}  mod.toml\n", Sha256::digest(bad.as_bytes()));
    reject(
        &zip(&[(MANIFEST, bad.as_bytes()), (CHECKSUMS, forged.as_bytes())]),
        "permission mismatch",
    );
}

#[test]
fn build_and_install_reject_embedded_roms() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join(MANIFEST), manifest()).unwrap();
    for ext in ["Z64", "v64", "n64", "rom", "NdD"] {
        reject(&zip(&[(&format!("file.{ext}"), b"a")]), "ROM payload");
    }
    for header in [
        [0x80, 0x37, 0x12, 0x40],
        [0x37, 0x80, 0x40, 0x12],
        [0x40, 0x12, 0x37, 0x80],
    ] {
        fs::write(root.join("README.md"), header).unwrap();
        assert!(build(root, None, false)
            .unwrap_err()
            .to_string()
            .contains("ROM payload"));
        reject(&zip(&[("README.md", &header)]), "ROM payload");
    }
}

#[cfg(unix)]
#[test]
fn build_and_install_refuse_filesystem_symlinks() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let project = root.join("project");
    fs::create_dir(&project).unwrap();
    fs::write(project.join(MANIFEST), manifest()).unwrap();
    fs::create_dir(root.join("outside")).unwrap();
    symlink(root.join("outside"), project.join("docs")).unwrap();
    assert!(build(&project, None, false).is_err());
    fs::remove_file(project.join("docs")).unwrap();
    build(&project, None, false).unwrap();
    symlink(root.join("project.fn64mod"), root.join("link")).unwrap();
    let paths = ProfilePaths::resolve(Some(root));
    assert!(install(&root.join("link"), None, true, &paths).is_err());
    symlink(root.join("outside"), root.join("destination")).unwrap();
    assert!(install(
        &root.join("project.fn64mod"),
        Some(&root.join("destination")),
        true,
        &paths
    )
    .is_err());
    assert_eq!(fs::read_dir(root.join("outside")).unwrap().count(), 0);
}

#[test]
fn build_flat_texture_folder_and_zip_match_and_install_under_profile() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let png = encode_rgba8_png(2, 2, &[0, 255, 0, 255].repeat(4)).unwrap();
    let hash = TextureHash::from_rgba8(2, 2, &[255, 0, 0, 255].repeat(4)).unwrap();
    let file = format!("{hash}.png");
    let digest = compute_pack_tree_digest(&[PackTreeEntry {
        canonical_filename: file.clone(),
        length: png.len() as u64,
        file_sha256: Sha256::digest(&png).into(),
    }])
    .to_hex();
    let text = manifest().replace(
        "\"settings.simulation\"",
        "\"settings.simulation\", \"textures.present\"",
    );
    fs::write(
        root.join(MANIFEST),
        format!(
            r#"{text}
[packages.texture_pack]
path = "textures.zip"
tree_sha256 = "{digest}"
target_sha256 = "{}"
"#,
            "0".repeat(64)
        ),
    )
    .unwrap();
    let pack = root.join("textures.zip");
    fs::write(&pack, zip(&[(&file, &png)])).unwrap();
    let a = root.join("first.fn64mod");
    let b = root.join("second.fn64mod");
    build(root, Some(&a), false).unwrap();
    fs::remove_file(&pack).unwrap();
    fs::create_dir(&pack).unwrap();
    fs::write(pack.join(&file), &png).unwrap();
    build(root, Some(&b), false).unwrap();
    assert_eq!(fs::read(&a).unwrap(), fs::read(&b).unwrap());
    let paths = ProfilePaths::resolve(Some(root));
    install(&a, None, false, &paths).unwrap();
    assert_eq!(
        fs::read(root.join("mods/example/textures.zip").join(file)).unwrap(),
        png
    );
    for name in ["v1", "approvals", "con", "lpt1.txt"] {
        assert_ne!(slug(&ProfileId::parse(name).unwrap()), name);
    }
}

#[test]
fn build_checks_rules_paths_and_declared_hashes_before_replacing_output() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let path = root.join(MANIFEST);
    let rules = b"81100000 1234\n80100004 00AA\n";
    let text = manifest()
        .replace("\"settings.simulation\"", "\"settings.simulation\", \"memory.read\", \"memory.write\"")
        .replace("memory_rules = []", &format!(
            r#"memory_rules = [{{ path = "rules/sample.gs", format = "gameshark", sha256 = "{:x}", target_sha256 = "{}" }}]"#,
            Sha256::digest(rules), "0".repeat(64)
        ));
    fs::create_dir(root.join("rules")).unwrap();
    fs::write(root.join("rules/sample.gs"), rules).unwrap();
    fs::write(&path, &text).unwrap();
    let out = root.join("test.fn64mod");
    build(root, Some(&out), false).unwrap();
    let old = fs::read(&out).unwrap();
    for bad in ["../sample.gs", "rules/sample.z64", "rules/missing.gs"] {
        fs::write(&path, text.replace("rules/sample.gs", bad)).unwrap();
        fs::write(root.join("rules/sample.z64"), rules).unwrap();
        assert!(build(root, Some(&out), true).is_err());
    }
    fs::write(&path, &text).unwrap();
    fs::write(root.join("rules/sample.gs"), b"changed").unwrap();
    assert!(build(root, Some(&out), true)
        .unwrap_err()
        .to_string()
        .contains("SHA-256 mismatch"));
    assert_eq!(fs::read(&out).unwrap(), old);
}

#[test]
fn install_rejects_oversized_container_before_reading() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("oversize.fn64mod");
    File::create(&path)
        .unwrap()
        .set_len(LIMITS.max_container_bytes as u64 + 1)
        .unwrap();
    let paths = ProfilePaths::resolve(Some(tmp.path()));
    assert!(install(&path, None, false, &paths)
        .unwrap_err()
        .to_string()
        .contains("oversized"));
    assert!(!tmp.path().join("mods").exists());
}
