//! End-to-end mod tools with the session crate's synthetic homebrew fixture.
use serde_json::Value;
use std::{path::Path, process::Command};

fn run(root: &Path, args: &[&str], success: bool) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_fn64"))
        .current_dir(root)
        .arg("mod")
        .args(args)
        .args(["--json", "--profile-dir", "user-data"])
        .output()
        .unwrap();
    assert_eq!(output.status.success(), success, "{output:?}");
    assert!(!root.join("user-data").exists());
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("{e}: {output:?}"))
}

#[cfg(not(fn64_runtime_rom))]
#[test]
fn mod_author_requires_production_discovery() {
    let dir = tempfile::tempdir().unwrap();
    for args in [
        &["build", "new"][..],
        &["install", "new.fn64mod"],
        &["validate", "profile.toml", "--rom", "base.z64"][..],
        &["init", "base.z64", "--patch", "a.ips", "--out", "new"],
    ] {
        let report = run(dir.path(), args, false);
        assert!(report["error"].as_str().unwrap().contains("runtime-rom"));
    }
    assert!(!dir.path().join("new").exists());
}

#[cfg(fn64_runtime_rom)]
#[path = "../../fn64-session/tests/support/elf_rom.rs"]
mod elf_rom;

#[cfg(fn64_runtime_rom)]
#[test]
fn mod_author_pins_ordered_stack_and_validates_without_storage() {
    use fn64_rom_intake::zip_crc32;
    use sha2::{Digest, Sha256};
    use std::fs;
    let hash = |bytes: &[u8]| format!("{:x}", Sha256::digest(bytes));
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut image = elf_rom::elf_rom(false, elf_rom::ENTRY, &elf_rom::segments());
    let base = hash(&image);
    let mut swapped = image.clone();
    for pair in swapped.chunks_exact_mut(2) {
        pair.reverse();
    }
    fs::write(root.join("base.v64"), &swapped).unwrap();

    let ips = b"PATCH\x00\x00\x3f\x00\x01\x01EOF";
    image[63] = 1;
    fs::write(root.join("first.ips"), ips).unwrap();
    // BPS SourceRead all but the last byte of a 16 KiB image, then TargetRead one.
    let mut bps = b"BPS1\x00\xff\x00\xff\x80\x78\x7e\x82\x81\x02".to_vec();
    bps.extend(zip_crc32(&image).to_le_bytes());
    *image.last_mut().unwrap() = 2;
    bps.extend(zip_crc32(&image).to_le_bytes());
    bps.extend(zip_crc32(&bps).to_le_bytes());
    fs::write(root.join("second.bps"), &bps).unwrap();
    // One VCD_SOURCE window, COPY 16383 bytes at offset zero and ADD one.
    let delta = [
        0xd6, 0xc3, 0xc4, 0, 0, 1, 0x81, 0x80, 0, 0, 13, 0x81, 0x80, 0, 0, 1, 4, 1, 3, 19, 0xff,
        0x7f, 2, 0,
    ];
    *image.last_mut().unwrap() = 3;
    fs::write(root.join("third.delta"), delta).unwrap();
    let init = [
        "init",
        "base.v64",
        "--patch",
        "first.ips",
        "--patch",
        "second.bps",
        "--patch",
        "third.delta",
        "--name",
        "My Stack",
        "--out",
        "package",
    ];
    let mut reversed = init;
    reversed.swap(3, 5);
    let failure = run(root, &reversed, false);
    assert!(failure["error"].as_str().unwrap().contains("patch step 0"));
    assert_eq!(fs::read_dir(root.join("package")).unwrap().count(), 0);
    let result = run(root, &init, true);
    assert_eq!(result["source_sha256"], base);
    assert_eq!(result["derived_sha256"], hash(&image));
    assert_eq!(result["id"], "my-stack");
    assert_eq!(result["patch_steps"], 3);
    assert_eq!(fs::read(root.join("base.v64")).unwrap(), swapped);
    assert_eq!(fs::read_dir(root.join("package")).unwrap().count(), 4);
    let manifest = root.join("package/profile.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    assert!(run(root, &init, false)["error"]
        .as_str()
        .unwrap()
        .contains("empty"));
    assert_eq!(fs::read_to_string(&manifest).unwrap(), text);
    fs::remove_file(root.join("second.bps")).unwrap();
    let validate = ["validate", "package/profile.toml", "--rom", "base.v64"];
    assert_eq!(run(root, &validate, true), result);

    let reject = |doc: &toml::Value, expected: &str| {
        fs::write(&manifest, toml::to_string(doc).unwrap()).unwrap();
        let failure = run(root, &validate, false);
        assert!(
            failure["error"].as_str().unwrap().contains(expected),
            "{failure}"
        );
    };
    let original: toml::Value = toml::from_str(&text).unwrap();
    let mut doc = original.clone();
    doc["packages"][0]["patches"]
        .as_array_mut()
        .unwrap()
        .swap(0, 1);
    reject(&doc, "patch step 0: input digest mismatch");
    let mut doc = original.clone();
    doc["packages"][0]["patches"][1]["sha256"] = "0".repeat(64).into();
    reject(&doc, "patch step 1: patch payload digest mismatch");
    let mut doc = original.clone();
    doc["source_sha256"] = "0".repeat(64).into();
    reject(&doc, "source ROM digest mismatch");
    let mut doc = original.clone();
    doc["output_sha256"] = "0".repeat(64).into();
    reject(&doc, "final patched ROM digest mismatch");
    let mut doc = original;
    let rules = b"50000202 0001\n81100000 1234\n88100004 00AA";
    fs::write(root.join("package/rules.gs"), rules).unwrap();
    doc["packages"][0]["memory_rules"] = toml::Value::try_from([serde_json::json!({
        "format": "gameshark", "path": "rules.gs", "sha256": hash(rules), "target_sha256": hash(&image),
    })]).unwrap();
    reject(&doc, "permission mismatch");
    doc["packages"][0]["permissions"] =
        toml::Value::try_from(["image.patch", "memory.read", "memory.write"]).unwrap();
    fs::write(&manifest, toml::to_string(&doc).unwrap()).unwrap();
    assert_eq!(run(root, &validate, true)["memory_rules"], 3);
    let overlap = b"50000202 0001\n81100000 1234\n88100003 00AA";
    fs::write(root.join("package/rules.gs"), overlap).unwrap();
    doc["packages"][0]["memory_rules"][0]["sha256"] = hash(overlap).into();
    reject(&doc, "writer conflict");
}

#[cfg(fn64_runtime_rom)]
#[test]
fn mod_bundle_deterministic_build_install_validate_round_trip() {
    use sha2::{Digest, Sha256};
    use std::fs;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let image = elf_rom::elf_rom(false, elf_rom::ENTRY, &elf_rom::segments());
    fs::write(root.join("base.z64"), image).unwrap();
    fs::write(root.join("change.ips"), b"PATCH\x00\x00\x3f\x00\x01\x01EOF").unwrap();
    let original = run(
        root,
        &[
            "init",
            "base.z64",
            "--patch",
            "change.ips",
            "--out",
            "sample",
        ],
        true,
    );
    fs::create_dir(root.join("sample/docs")).unwrap();
    fs::write(root.join("sample/docs/tips.txt"), "Some tips").unwrap();
    fs::write(root.join("sample/README.md"), "Example").unwrap();
    fs::write(root.join("sample/unrelated.bin"), "private").unwrap();
    let build = ["build", "sample"];
    let first = run(root, &build, true);
    let bytes = fs::read(root.join("sample.fn64mod")).unwrap();
    assert_eq!(first["entry_count"], 5);
    assert_eq!(first["bytes"], bytes.len());
    assert_eq!(first["sha256"], format!("{:x}", Sha256::digest(&bytes)));
    assert!(run(root, &build, false)["error"]
        .as_str()
        .unwrap()
        .contains("--force"));
    fs::rename(
        root.join("sample/profile.toml"),
        root.join("sample/mod.toml"),
    )
    .unwrap();
    run(
        root,
        &["build", "sample/mod.toml", "--out", "second.fn64mod"],
        true,
    );
    assert_eq!(bytes, fs::read(root.join("second.fn64mod")).unwrap());
    assert_eq!(first, run(root, &["build", "sample", "--force"], true));
    let install = ["install", "sample.fn64mod", "--dest", "installed"];
    let result = run(root, &install, true);
    assert_eq!(result["profile"], "installed/mod.toml");
    assert_eq!(
        fs::read(root.join("installed/docs/tips.txt")).unwrap(),
        b"Some tips"
    );
    assert!(!root.join("installed/unrelated.bin").exists());
    let resolved = run(
        root,
        &["validate", "installed/mod.toml", "--rom", "base.z64"],
        true,
    );
    assert_eq!(resolved["receipt_sha256"], original["receipt_sha256"]);
    assert!(run(root, &install, false)["error"]
        .as_str()
        .unwrap()
        .contains("--force"));
    fs::write(root.join("installed/old"), b"keep").unwrap();
    let replace = [
        "install",
        "sample.fn64mod",
        "--dest",
        "installed",
        "--force",
    ];
    fs::write(root.join("sample.fn64mod"), b"broken").unwrap();
    run(root, &replace, false);
    assert_eq!(fs::read(root.join("installed/old")).unwrap(), b"keep");
    fs::write(root.join("sample.fn64mod"), &bytes).unwrap();
    run(root, &replace, true);
    assert!(!root.join("installed/old").exists());
    fs::remove_file(root.join("sample/step-00.ips")).unwrap();
    run(root, &["build", "sample", "--force"], false);
    assert_eq!(fs::read(root.join("sample.fn64mod")).unwrap(), bytes);
}
