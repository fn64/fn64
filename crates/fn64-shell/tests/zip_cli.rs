#![cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]

#[path = "../src/zip_fixture.rs"]
mod zip_fixture;

use std::process::Command;
use zip_fixture::build_zip;

#[test]
fn zip_direct_launch_reports_invalid_archives_without_modifying_them() {
    let profile = tempfile::tempdir().unwrap();
    let path = profile.path().join("sample.ZIP");
    let mut encrypted = build_zip(&[("copy.z64", &[0; 64], 0)]);
    let central = encrypted
        .windows(4)
        .position(|s| s == b"PK\x01\x02")
        .unwrap();
    let mut unsupported = encrypted.clone();
    encrypted[6] = 1;
    encrypted[central + 8] = 1;
    unsupported[8] = 12;
    unsupported[central + 10] = 12;
    for (bytes, reason) in [
        (build_zip(&[]), "No N64 ROM"),
        (
            build_zip(&[("one.z64", &[0; 64], 0), ("two.n64", &[0; 64], 8)]),
            "2 ROMs",
        ),
        (encrypted, "encrypted ZIP"),
        (unsupported, "unsupported ZIP compression"),
        (b"PK\x03\x04".to_vec(), "truncated ZIP"),
    ] {
        std::fs::write(&path, &bytes).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_fn64"))
            .arg(&path)
            .arg("--profile-dir")
            .arg(profile.path())
            .arg("--no-native")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .output()
            .unwrap();
        let message = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{message}");
        assert!(
            message.contains(reason) && !message.contains("panicked"),
            "{message}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }
}
