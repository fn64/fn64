use super::*;
use fn64_rom_intake::{zip_crc32, BoundedZipArchive, ZipInspectionError};
use std::fs;
use std::io::Write;

// Free-form input is intentionally unrepresentable in the event log.
const DIRTY: &str = concat!(
    "user=private-person /home/private-person/\u{96ea}/loose.z64 /Users/private-person/thing.rom\n",
    r"C:\Users\private-person\cart.v64 \\machine\share\archive.zip ",
    "relative/hidden.n64 bare.z64 192.0.2.7:4200 [2001:db8::9]:1234 fe80::8123%4\n",
    "room=7xq9 nickname=hidden-user #key=invite-secret #psk=secret-token ",
    "#KeY=mixed-fragment %23psk%3Dencoded-fragment Authorization: Bearer private-bearer\n",
    "wss://relay-user:relay-pass@relay.invalid/path?auth=secret-query"
);

fn fixture(raw: &str, connected: bool) -> Snapshot {
    let mut info = wgpu::AdapterInfo::new(wgpu::DeviceType::IntegratedGpu, wgpu::Backend::Metal);
    info.name = format!("device-{raw}");
    info.driver = format!("driver-{raw}");
    info.driver_info = format!("details-{raw}");
    info.device_pci_bus_id = format!("bus-{raw}");
    info.vendor = 42;
    info.device = 77;
    let video = VideoConfig {
        rom_sha: Some(format!("identity-{raw}")),
        config_dir_override: Some(raw.into()),
        crt_override: Some(CrtMode::Scanlines),
        ..Default::default()
    };
    let runtime = Runtime::project(
        raw,
        ExecutionLane::NativeOverlays.into(),
        Some(false),
        &video,
        connected.then(|| (Adapter::from(&info), true)),
        ControllerFamily::Unknown,
    );
    let controllers = std::array::from_fn(|port| {
        crate::gamepad::evaluate_port_hardware_report(
            port,
            connected.then(|| format!("controller-{port}-{raw}")),
            true,
            false,
            false,
            false,
        )
        .into()
    });
    let start = Instant::now();
    let now = start + Duration::from_secs(5);
    let mut history = History::default();
    history.push(start, Event::Startup);
    history.push(now, Event::RomRejected);
    Snapshot {
        build: Build::from_revision(Some(raw)),
        runtime,
        controllers,
        events: history.snapshot(now),
    }
}

#[test]
fn dirty_sources_cannot_change_any_archive_byte() {
    let bytes = fixture(DIRTY, true).zip().unwrap();
    assert_eq!(bytes, fixture("other-private-input", true).zip().unwrap());
    let zip = BoundedZipArchive::from_bytes(bytes.clone(), Default::default()).unwrap();
    let mut checked = vec![bytes];
    for i in 0..4 {
        checked.push(zip.read_member_bytes(i, archive::LIMIT).unwrap());
    }
    for contents in checked {
        let text = String::from_utf8_lossy(&contents);
        for canary in DIRTY.split_whitespace().chain([
            "private-person",
            "\u{96ea}",
            "loose.z64",
            "cart.v64",
            "archive.zip",
            "hidden.n64",
            "192.0.2.7",
            "2001:db8",
            "7xq9",
            "invite-secret",
            "secret-token",
            "mixed-fragment",
            "encoded-fragment",
            "relay-pass",
            "relay.invalid",
            "secret-query",
            "#key=",
            "#psk=",
        ]) {
            assert!(!text.contains(canary), "leaked {canary}");
        }
    }
}

#[test]
fn stored_zip_limit_includes_headers_and_crc_is_checked() {
    assert_eq!(zip_crc32(b"123456789"), 0xcbf43926);
    let overhead = archive::stored(Default::default()).unwrap().len();
    let sized = |n| archive::stored([vec![0; n], vec![], vec![], vec![]]);
    assert_eq!(
        sized(archive::LIMIT - overhead).unwrap().len(),
        archive::LIMIT
    );
    assert!(sized(archive::LIMIT - overhead + 1).is_err());
    let mut bytes = fixture("", false).zip().unwrap();
    bytes[30 + "build.json".len()] ^= 1;
    let zip = BoundedZipArchive::from_bytes(bytes, Default::default()).unwrap();
    assert!(matches!(
        zip.read_member_bytes(0, archive::LIMIT),
        Err(ZipInspectionError::CrcMismatch { .. })
    ));
}

#[test]
fn history_expires_and_evicts_in_order() {
    let mut history = History::default();
    let now = Instant::now();
    for i in 0..=HISTORY {
        history.push(
            now + Duration::from_millis(100 * i as u64),
            Event::PadConnected,
        );
    }
    let events = history.snapshot(now + WINDOW);
    assert_eq!(events.len(), HISTORY);
    assert_eq!(events[0].seconds_ago, 59);
    assert!(events
        .windows(2)
        .all(|w| w[0].seconds_ago >= w[1].seconds_ago));
    assert!(history.snapshot(now + WINDOW * 2).is_empty());
}

#[test]
fn no_device_no_recorder_and_empty_history_are_valid() {
    let mut snapshot = fixture("", false);
    snapshot.events.clear();
    let zip = BoundedZipArchive::from_bytes(snapshot.zip().unwrap(), Default::default()).unwrap();
    let json = |i| {
        serde_json::from_slice::<serde_json::Value>(
            &zip.read_member_bytes(i, archive::LIMIT).unwrap(),
        )
        .unwrap()
    };
    assert_eq!(json(1)["adapter"], serde_json::Value::Null);
    for port in json(2).as_array().unwrap() {
        assert_eq!(port["gamepad_connected"], false);
        assert_eq!(port["host_haptic_support"], "no_gamepad");
    }
    assert!(zip.read_member_bytes(3, archive::LIMIT).unwrap().is_empty());
}

#[test]
fn publication_is_private_atomic_no_clobber_and_cleans_up_failures() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().canonicalize().unwrap();
    let first = dir.join("fn64-diagnostics-42-0.zip");
    let second = dir.join("fn64-diagnostics-42-1.zip");
    fs::write(&first, b"existing").unwrap();
    let path = archive::write_report(&dir, 42, |file| {
        file.write_all(b"first")?;
        assert!(!second.exists());
        file.write_all(b"second")
    })
    .unwrap();
    assert_eq!(path, second);
    assert_eq!(fs::read(&path).unwrap(), b"firstsecond");
    assert_eq!(fs::read(&first).unwrap(), b"existing");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
    }
    assert!(archive::write_report(&dir, 43, |file| {
        file.write_all(b"partial")?;
        Err(io::ErrorKind::WriteZero.into())
    })
    .is_err());
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
    assert!(archive::publish(&first, &[]).is_err());
}

#[cfg(unix)]
#[test]
fn symlinks_in_ancestors_directory_and_final_name_are_refused() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().canonicalize().unwrap();
    let link = dir.join("link");
    symlink(&dir, &link).unwrap();
    assert!(archive::publish(&link, b"test").is_err());
    assert!(archive::publish(&link.join("subdir"), b"test").is_err());
    assert!(!dir.join("subdir").exists());
    let victim = dir.join("victim");
    symlink(&victim, dir.join("fn64-diagnostics-42-0.zip")).unwrap();
    assert!(archive::write_report(&dir, 42, |file| file.write_all(b"test")).is_err());
    assert!(!victim.exists());
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
}

#[test]
fn simultaneous_publishers_get_distinct_complete_files() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().canonicalize().unwrap();
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for data in [b"one", b"two"] {
            let (dir, barrier) = (&dir, &barrier);
            let publish = move || {
                archive::write_report(dir, 7, |f| {
                    f.write_all(data)?;
                    barrier.wait();
                    Ok(())
                })
                .unwrap()
            };
            scope.spawn(move || assert_eq!(fs::read(publish()).unwrap(), data));
        }
    });
    assert_eq!(fs::read_dir(dir).unwrap().count(), 2);
}

#[test]
fn worker_coalesces_requests_wakes_and_exports_only_the_four_members() {
    let root = tempfile::tempdir().unwrap();
    let profile =
        crate::profile_paths::ProfilePaths::resolve(Some(&root.path().canonicalize().unwrap()));
    let dir = profile.bug_reports_dir();
    fs::create_dir_all(&dir).unwrap();
    for name in [
        "fn64.log",
        "build.log",
        "trial.log",
        "room.json",
        "title.txt",
    ] {
        fs::write(dir.join(name), DIRTY).unwrap();
    }
    let mut export = Export::Ready;
    let (tx, rx) = mpsc::channel();
    export.start(
        dir.clone(),
        || fixture(DIRTY, true),
        move || tx.send(()).unwrap(),
    );
    export.start(
        dir.clone(),
        || panic!("duplicate capture"),
        || panic!("duplicate worker"),
    );
    assert!(matches!(export.status(), DiagnosticStatus::Writing));
    rx.recv_timeout(Duration::from_secs(10)).unwrap();
    export.poll();
    assert!(matches!(export.status(), DiagnosticStatus::Saved(_)));
    let files: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "zip"))
        .collect();
    assert_eq!(files.len(), 1);
    assert_eq!(
        fs::read(&files[0]).unwrap(),
        fixture("clean", true).zip().unwrap()
    );
    let result = std::process::Command::new(if cfg!(windows) { "python" } else { "python3" })
        .args(["-I", "-c", include_str!("verify.py")])
        .arg(&files[0])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn worker_reports_failure_without_displaying_raw_error_and_allows_retry() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().canonicalize().unwrap().join("bug-reports");
    fs::write(&dir, b"blocked").unwrap();
    let mut export = Export::Ready;
    for attempt in 0..2 {
        let (tx, rx) = mpsc::channel();
        export.start(
            dir.clone(),
            || fixture("", false),
            move || tx.send(()).unwrap(),
        );
        rx.recv_timeout(Duration::from_secs(10)).unwrap();
        export.poll();
        if attempt == 0 {
            assert!(matches!(export.status(), DiagnosticStatus::Failed));
            assert_eq!(fs::read(&dir).unwrap(), b"blocked");
            fs::remove_file(&dir).unwrap();
        } else {
            assert!(matches!(export.status(), DiagnosticStatus::Saved(_)));
        }
    }
}
