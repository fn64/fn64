//! Exercise the real selector command on a synthetic boot that immediately returns.
use std::{fs, process::Command, time::SystemTime};

#[test]
fn select_boot_capture_reports_exhaustion_and_preserves_existing_output() {
    let nonce = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("fn64-selector-{}-{nonce}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let rom = dir.join("input.z64");
    let output = dir.join("receipt.json");
    let mut bytes = vec![0; 0x3000];
    bytes[..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
    bytes[8..12].copy_from_slice(&0x8000_0400u32.to_be_bytes());
    bytes[0x1000..0x1004].copy_from_slice(&0x03e0_0008u32.to_be_bytes());
    fs::write(&rom, &bytes).unwrap();

    let select = || {
        Command::new(env!("CARGO_BIN_EXE_fn64-discover"))
            .args(["select-boot-capture", "--rom"])
            .arg(&rom)
            .arg("--output")
            .arg(&output)
            .output()
            .unwrap()
    };
    let refused = select();
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    let report: serde_json::Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(report.get("selected_index"), Some(&serde_json::Value::Null));
    let attempts = report["attempts"].as_array().unwrap();
    let ladder = fn64_discover::boot_capture::BOOT_CAPTURE_LADDER_V2;
    assert_eq!(attempts.len(), ladder.len());
    for (attempt, cfg) in attempts.iter().zip(ladder) {
        assert_eq!(attempt["instruction_budget"], cfg.instruction_budget);
        assert_eq!(
            attempt["rsp_launch_policy"],
            serde_json::json!(cfg.rsp_launch_policy)
        );
        if cfg.input_schedule.is_neutral() {
            assert!(
                attempt.get("input_schedule").is_none(),
                "neutral attempts must omit input_schedule"
            );
        } else {
            assert_eq!(
                attempt["input_schedule"],
                serde_json::json!(cfg.input_schedule)
            );
        }
        if cfg.vi_cadence.is_legacy() {
            assert!(
                attempt.get("vi_cadence").is_none(),
                "legacy-cadence attempts must omit vi_cadence"
            );
        } else {
            assert_eq!(attempt["vi_cadence"], serde_json::json!(cfg.vi_cadence));
        }
        assert_eq!(attempt["status"], "capture_refused");
        assert!(!attempt["error"].as_str().unwrap().is_empty());
    }
    assert!(!output.exists());

    fs::write(&output, b"existing").unwrap();
    let occupied = select();
    assert_eq!(occupied.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&occupied.stderr).contains("already exists"));
    assert_eq!(fs::read(&output).unwrap(), b"existing");
    assert_eq!(fs::read(&rom).unwrap(), bytes);
    fs::remove_dir_all(dir).unwrap();
}
