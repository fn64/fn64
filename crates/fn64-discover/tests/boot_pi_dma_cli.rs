use std::process::Command;

#[test]
fn pairing_report_is_private_and_cold_preparation_is_opt_in() {
    let root = std::env::temp_dir().join(format!("fn64-pairing-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("private-input");
    let run = |input: &std::path::Path, cold: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fn64-discover"));
        cmd.arg("diagnose-boot-pi-dma").arg(input);
        if cold {
            cmd.arg("--cold-preparation");
        }
        cmd.output().unwrap()
    };
    assert!(!run(&root, false).status.success());
    std::fs::write(&path, [0u8; 64]).unwrap();
    assert!(!run(&path, false).status.success());
    let mut bytes = vec![0u8; 0x2000];
    bytes[..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
    bytes[8..12].copy_from_slice(&0x8000_0400u32.to_be_bytes());
    bytes[0x20..0x27].copy_from_slice(b"PRIVATE");
    std::fs::write(&path, bytes).unwrap();
    for cold in [false, true] {
        let output = run(&path, cold);
        assert!(output.status.success(), "{:?}", output.stderr);
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(!text.contains("PRIVATE") && !text.contains("private-input"));
        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(json["schema"], "fn64.boot-pi-dma-pairs.v1");
        assert_eq!(json["rom_prefix"].as_str().unwrap().len(), 12);
        assert_eq!(json["status"], "unavailable");
        assert_eq!(json["reason"], "boot_mapping");
        assert_eq!(json.get("cold").is_some(), cold);
    }
    #[cfg(unix)]
    {
        let link = root.join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(!run(&link, false).status.success());
    }
    let file = std::fs::File::create(&path).unwrap();
    file.set_len(fn64_discover::cold_sweep::COLD_ROM_MAX_INPUT_BYTES as u64 + 1).unwrap();
    drop(file);
    assert!(!run(&path, false).status.success());
    std::fs::remove_dir_all(root).unwrap();
}
