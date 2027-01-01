//! Synthetic inputs and a local compiler fixture exercise the installed protocol.
use serde_json::{json, Value};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn invoke(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fn64"))
        .current_dir(root)
        .args(args)
        .arg("--profile-dir")
        .arg(root)
        .env_remove("ROM")
        .env_remove("FN64_ROM")
        .output()
        .unwrap()
}

fn report(root: &Path, args: &[&str], ok: bool) -> Value {
    let out = invoke(root, args);
    assert_eq!(out.status.success(), ok, "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"))
}

fn image(tag: u8) -> Vec<u8> {
    let mut bytes = vec![0; 0x1000];
    bytes[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
    bytes[63] = tag;
    bytes[32..41].copy_from_slice(b"Synthetic");
    bytes
}

#[test]
fn inspect_normalizes_all_orders_and_reports_invalid_input() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut sha = None;
    for (name, width) in [("z64", 1), ("v64", 2), ("n64", 4)] {
        let mut bytes = image(1);
        for word in bytes.chunks_exact_mut(width) {
            word.reverse();
        }
        let file = format!("cart.{name}");
        fs::write(root.join(&file), bytes).unwrap();
        let row = report(root, &["inspect", &file, "--json"], true);
        assert_eq!(row["byte_order"], name);
        assert_eq!(row["size_bytes"], 4096);
        assert_eq!(row["title"], "Synthetic");
        assert_eq!(row["sha256"].as_str().unwrap().len(), 64);
        assert_eq!(&row["sha256"], sha.get_or_insert(row["sha256"].clone()));
    }
    assert!(report(root, &["inspect", "missing", "--json"], false)["error"].is_string());
}

#[test]
fn doctor_is_offline_and_cache_pruning_preserves_player_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let sha = "a".repeat(64);
    let old = "b".repeat(40);
    let engine = root.join("aot-engine").join(&old);
    let game = root.join("aot-cache").join(&sha);
    let states = root.join("states").join(&sha);
    for path in [
        &game,
        &states,
        &engine,
        &root.join("saves"),
        &root.join("roms"),
    ] {
        fs::create_dir_all(path).unwrap();
    }
    let player = [
        root.join("saves/save.sav"),
        root.join("roms/cart.z64"),
        states.join("slot-1.state"),
        engine.join("cart.v64"),
        game.join("save.eep"),
    ];
    for path in &player {
        fs::write(path, b"keep").unwrap();
    }
    fs::write(
        engine.join("engine.json"),
        json!({"revision":old}).to_string(),
    )
    .unwrap();
    let generated = [
        game.join(format!("fn64-{sha}")),
        states.join("quick-launch.state"),
        engine.join("fn64-discover"),
    ];
    for path in &generated {
        fs::write(path, b"cache").unwrap();
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root.join("saves"), root.join("states").join("c".repeat(64)))
            .unwrap();
        fs::write(root.join("saves/quick-launch.state"), b"save").unwrap();
    }
    let health = report(root, &["doctor", "--json"], true);
    assert_eq!(health["relay"], "skipped");
    assert_eq!(health["binary_sha256"].as_str().unwrap().len(), 64);
    let cache = report(root, &["cache", "list", "--json"], true);
    assert_eq!(cache["entries"].as_array().unwrap().len(), 3);
    assert_eq!(cache["bytes"], health["cache_bytes"]);
    report(root, &["cache", "clean", "--dry-run", "--json"], true);
    for path in &generated {
        assert!(path.exists());
    }
    #[cfg(feature = "runtime-rom")]
    {
        report(root, &["cache", "clean", "--keep-current", "--json"], true);
        assert!(generated[0].exists() && generated[1].exists());
        assert!(!generated[2].exists());
        report(root, &["cache", "clean", "--json"], true);
        assert!(!generated[0].exists() && !generated[1].exists());
    }
    #[cfg(unix)]
    assert!(root.join("saves/quick-launch.state").exists());
    for path in &player {
        assert_eq!(fs::read(path).unwrap(), b"keep");
    }
}

#[test]
fn play_exports_portable_defaults_and_shell_scripts() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let out = invoke(
        root,
        &[
            "play",
            "sample.z64",
            "--preset",
            "hd-widescreen",
            "--fullscreen",
            "--render-scale",
            "2x",
            "--volume",
            "70",
            "--export-config",
            "defaults.toml",
        ],
    );
    assert!(out.status.success(), "{out:?}");
    let out = invoke(root, &["--config", "defaults.toml", "--print-config"]);
    assert!(out.status.success(), "{out:?}");
    let config: toml::Table = toml::from_str(std::str::from_utf8(&out.stdout).unwrap()).unwrap();
    assert_eq!(config["video"]["render-scale"].as_str(), Some("2x"));
    assert_eq!(config["audio"]["volume"].as_float(), Some(0.7));
    assert!(!config.contains_key("rom"));
    for shell in ["bash", "fish", "powershell", "zsh"] {
        let out = Command::new(env!("CARGO_BIN_EXE_fn64"))
            .args(["completions", shell])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let script = String::from_utf8(out.stdout).unwrap();
        for word in [
            "recompile", "--resume", "mod", "init", "validate", "build", "install", "--dest",
        ] {
            assert!(
                script.split_whitespace().any(|token| token == word),
                "{shell}: {word}"
            );
        }
    }
}

#[cfg(all(unix, feature = "runtime-rom"))]
fn install_engine(root: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let rev = env!("FN64_BUILD_SHA");
    let engine = root.join("aot-engine").join(rev);
    fs::create_dir_all(&engine).unwrap();
    fs::write(
        engine.join("engine.json"),
        json!({"revision":rev,"toolchain_bin":engine}).to_string(),
    )
    .unwrap();
    let rustc = engine.join("rustc");
    fs::write(&rustc, "#!/bin/sh\necho 'rustc 1.100.0 (0ef1bc386 2026-11-09)'\n").unwrap();
    fs::set_permissions(&rustc, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(engine.join("shell.jsonl"), "").unwrap();
    let compiler = engine.join("fn64-discover");
    let script = r#"#!/bin/sh
set -eu
while [ "$#" -gt 0 ]; do
    case "$1" in
        --out) out=$2 ;;
        --rom) rom=$2 ;;
    esac
    shift
done
sha=$(shasum -a 256 "$rom" | cut -d' ' -f1)
echo "$FN64_RECOMPILE_JOBS" >> calls
printf 'executable' > "$out"
printf '{"schema":"fn64.aot-probe.build.v1","status":"built","rom_sha256":"%s","fn64_sha":"%s","profile":"play-native","overlay_policy":"native","timing_revision":"CLOCK","dirty":"false","build_secs":1.0,"functions":12,"native_words":3,"staged_words":4}\n' "$sha" "$(basename "$PWD")"
"#;
    fs::write(
        &compiler,
        script.replace("CLOCK", fn64_boot_harness::field_replay::TIMING_REVISION),
    )
    .unwrap();
    fs::set_permissions(&compiler, fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir(engine.join("scripts")).unwrap();
    fs::write(
        engine.join("scripts/fn64-pack.py"),
        include_bytes!("../../../scripts/fn64-pack.py"),
    )
    .unwrap();
    engine
}

#[cfg(all(unix, feature = "runtime-rom"))]
#[test]
fn batch_deduplicates_recovers_and_only_resumes_verified_outputs() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let engine = install_engine(root);
    fs::create_dir_all(root.join("games/nested")).unwrap();
    fs::write(root.join("games/bad.n64"), "invalid").unwrap();
    let mut bytes = image(1);
    fs::write(root.join("games/first.z64"), &bytes).unwrap();
    for pair in bytes.chunks_exact_mut(2) {
        pair.reverse();
    }
    fs::write(root.join("games/nested/second.V64"), bytes).unwrap();
    fs::write(root.join("games/third.z64"), image(2)).unwrap();
    let args = [
        "recompile",
        "games",
        "--out",
        "build",
        "--resume",
        "--recursive",
        "--jobs",
        "3",
        "--json",
    ];
    let first = report(root, &args, false);
    assert_eq!(first["failed"], 1, "{first}");
    assert_eq!(first["duplicates"], 1);
    assert_eq!(first["built"], 2);
    assert_eq!(first["results"][1]["native_percent"], 75.0);
    assert_eq!(first["results"][1]["functions"], 12);
    fs::remove_file(root.join("games/bad.n64")).unwrap();
    assert_eq!(report(root, &args, true)["resumed"], 2);
    let binary = first["results"][1]["output"].as_str().unwrap();
    fs::write(binary, "corrupt").unwrap();
    let repaired = report(root, &args, true);
    assert_eq!(repaired["built"], 1);
    assert_eq!(repaired["resumed"], 1);
    assert_eq!(
        fs::read_to_string(engine.join("calls")).unwrap(),
        "3\n3\n3\n"
    );
    let into = report(
        root,
        &["recompile", "games/first.z64", "--into-app-cache", "--json"],
        true,
    );
    assert_eq!(into["built"], 1);
    assert_eq!(
        report(root, &["inspect", "games/first.z64", "--json"], true)["cached_aot"],
        "awaiting trial"
    );
    let package = report(
        root,
        &[
            "pack",
            binary,
            "--target",
            "linux",
            "--romless",
            "--preset",
            "crt-purist",
            "--json",
        ],
        true,
    );
    let out = Path::new(package["output"].as_str().unwrap());
    assert!(out.join("share/fn64.toml").is_file());
    assert!(!out.join("share/rom").exists());
}

#[cfg(all(unix, feature = "runtime-rom"))]
#[test]
fn standalone_resume_reuses_only_the_matching_bundle() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    install_engine(root);
    fs::write(root.join("game.z64"), image(1)).unwrap();
    let args = [
        "recompile",
        "game.z64",
        "--pack-standalone",
        "--target",
        "linux",
        "--resume",
        "--json",
    ];
    let first = report(root, &args, true);
    let next = report(root, &args, true);
    assert_eq!(first["built"], 1);
    assert_eq!(next["resumed"], 1);
    assert_eq!(next["results"][0]["status"], "resumed");
    for key in ["output", "bundle"] {
        let path = first["results"][0][key].as_str().unwrap();
        assert!(Path::new(path).exists());
        assert_eq!(next["results"][0][key], path);
    }
    let bundle = Path::new(first["results"][0]["bundle"].as_str().unwrap());
    let romless = [&args[..], &["--romless"]].concat();
    assert_eq!(report(root, &romless, false)["failed"], 1);
    assert!(bundle.join("share/rom/game.z64").is_file());
    fs::write(bundle.join("bin/GameRuntime"), "changed").unwrap();
    assert_eq!(report(root, &args, false)["failed"], 1);
    assert_eq!(
        fs::read(bundle.join("bin/GameRuntime")).unwrap(),
        b"changed"
    );
}

#[cfg(all(unix, feature = "runtime-rom"))]
#[test]
fn standalone_defaults_stay_out_of_the_desktop_cache() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    install_engine(root);
    fs::write(root.join("game.z64"), image(1)).unwrap();
    fs::create_dir(root.join("config")).unwrap();
    fs::write(root.join("config/fn64.toml"), "quick-launch = true").unwrap();
    fs::write(root.join("defaults.toml"), "quick-launch = false").unwrap();
    let args = [
        "recompile",
        "game.z64",
        "--into-app-cache",
        "--preset",
        "crt-purist",
        "--json",
    ];
    let rejected = report(root, &args, false);
    assert!(rejected["error"]
        .as_str()
        .unwrap()
        .contains("--pack-standalone"));
    assert!(!root.join("aot-cache").exists());
    let pack = [
        &args[..],
        &[
            "--pack-standalone",
            "--target",
            "linux",
            "--config",
            "defaults.toml",
            "--resume",
        ],
    ]
    .concat();
    let first = report(root, &pack, true);
    let row = &first["results"][0];
    let config = Path::new(row["output"].as_str().unwrap()).with_file_name("fn64.toml");
    assert!(!config.exists());
    assert_eq!(
        fs::read_to_string(root.join("config/fn64.toml")).unwrap(),
        "quick-launch = true"
    );
    let bundle = Path::new(row["bundle"].as_str().unwrap());
    let text = fs::read_to_string(bundle.join("share/fn64.toml")).unwrap();
    assert!(text.contains("crt-purist") && text.contains("quick-launch = false"));
    assert_eq!(report(root, &pack, true)["resumed"], 1);
    fs::write(root.join("defaults.toml"), "quick-launch = true").unwrap();
    assert_eq!(report(root, &pack, false)["failed"], 1);
    assert!(!config.exists());
}

#[cfg(all(unix, feature = "runtime-rom"))]
#[test]
fn recompile_and_pack_default_to_auto_parallelism_and_honor_overrides() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let engine = install_engine(root);
    fs::write(root.join("game.z64"), image(1)).unwrap();

    let cores = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1);
    let expected_auto = if cores <= 8 {
        cores.max(1)
    } else {
        cores.saturating_sub(2).max(8)
    };
    assert!(expected_auto >= 1);
    if cores > 1 {
        assert!(expected_auto > 1);
    }

    let run_with_jobs_env = |args: &[&str], env_jobs: Option<&str>, ok: bool| -> Value {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fn64"));
        cmd.current_dir(root)
            .args(args)
            .arg("--profile-dir")
            .arg(root)
            .env_remove("ROM")
            .env_remove("FN64_ROM");
        match env_jobs {
            Some(val) => {
                cmd.env("FN64_RECOMPILE_JOBS", val);
            }
            None => {
                cmd.env_remove("FN64_RECOMPILE_JOBS");
            }
        }
        let out = cmd.output().unwrap();
        assert_eq!(out.status.success(), ok, "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"))
    };

    // 1. Default `fn64 recompile` without --jobs or FN64_RECOMPILE_JOBS uses auto-parallelism.
    let auto_rec = run_with_jobs_env(
        &["recompile", "game.z64", "--out", "out-auto", "--json"],
        None,
        true,
    );
    assert_eq!(auto_rec["built"], 1);

    // 2. FN64_RECOMPILE_JOBS overrides the default when --jobs is omitted.
    let env_rec = run_with_jobs_env(
        &["recompile", "game.z64", "--out", "out-env", "--json"],
        Some("5"),
        true,
    );
    assert_eq!(env_rec["built"], 1);

    // 3. Explicit --jobs 1 beats FN64_RECOMPILE_JOBS and auto-parallelism.
    let cli_one = run_with_jobs_env(
        &[
            "recompile",
            "game.z64",
            "--out",
            "out-one",
            "--jobs",
            "1",
            "--json",
        ],
        Some("5"),
        true,
    );
    assert_eq!(cli_one["built"], 1);

    // 4. Explicit --jobs 4 overrides the default cleanly.
    let cli_four = run_with_jobs_env(
        &[
            "recompile",
            "game.z64",
            "--out",
            "out-four",
            "--jobs",
            "4",
            "--json",
        ],
        None,
        true,
    );
    assert_eq!(cli_four["built"], 1);

    // 5. Invalid FN64_RECOMPILE_JOBS is rejected cleanly when --jobs is omitted.
    let bad_env = run_with_jobs_env(
        &["recompile", "game.z64", "--out", "out-bad", "--json"],
        Some("0"),
        false,
    );
    assert!(
        bad_env["error"]
            .as_str()
            .unwrap_or_default()
            .contains("FN64_RECOMPILE_JOBS"),
        "{bad_env}"
    );

    // 6. `fn64 pack` from a ROM uses auto-parallelism by default and honors FN64_RECOMPILE_JOBS.
    let pack_auto = run_with_jobs_env(
        &["pack", "game.z64", "--target", "linux", "--out", "pkg-auto", "--json"],
        None,
        true,
    );
    assert!(Path::new(pack_auto["output"].as_str().unwrap()).exists());
    let pack_env = run_with_jobs_env(
        &["pack", "game.z64", "--target", "linux", "--out", "pkg-env", "--json"],
        Some("2"),
        true,
    );
    assert!(Path::new(pack_env["output"].as_str().unwrap()).exists());

    assert_eq!(
        fs::read_to_string(engine.join("calls")).unwrap(),
        format!("{expected_auto}\n5\n1\n4\n{expected_auto}\n2\n")
    );
}

#[cfg(all(target_os = "linux", feature = "runtime-rom"))]
#[test]
fn batch_handles_non_utf8_filenames() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    install_engine(root);
    fs::create_dir(root.join("games")).unwrap();
    fs::write(
        root.join("games")
            .join(std::ffi::OsStr::from_bytes(b"a\xff.z64")),
        image(1),
    )
    .unwrap();
    fs::write(root.join("games/b.z64"), image(2)).unwrap();
    let result = report(root, &["recompile", "games", "--json"], true);
    assert_eq!(result["built"], 2);
    assert_eq!(result["results"][0]["source"], "games/a\u{fffd}.z64");
}

#[test]
fn metadata_and_doctor_bypass_corrupt_or_legacy_user_config() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let cfg_dir = root.join("config");
    fs::create_dir_all(&cfg_dir).unwrap();
    let cfg_path = cfg_dir.join("fn64.toml");
    let garbage = "[[[not valid toml ===\nrender = ???\n";
    fs::write(&cfg_path, garbage).unwrap();

    // 1. --print-build-info succeeds with valid JSON and zero config failure
    //    (both with --profile-dir and without --profile-dir under a corrupt XDG_CONFIG_HOME).
    let build_info = report(root, &["--print-build-info"], true);
    assert!(build_info["version"].is_string(), "{build_info}");
    assert!(build_info["features"].is_array(), "{build_info}");

    let xdg_root = root.join("xdg");
    let xdg_cfg_dir = xdg_root.join("fn64");
    fs::create_dir_all(&xdg_cfg_dir).unwrap();
    fs::write(xdg_cfg_dir.join("fn64.toml"), garbage).unwrap();
    let bare_build_info = Command::new(env!("CARGO_BIN_EXE_fn64"))
        .arg("--print-build-info")
        .env("XDG_CONFIG_HOME", &xdg_root)
        .env_remove("ROM")
        .env_remove("FN64_ROM")
        .output()
        .unwrap();
    assert!(bare_build_info.status.success(), "{bare_build_info:?}");
    let bare_json: Value = serde_json::from_slice(&bare_build_info.stdout).unwrap();
    assert!(bare_json["version"].is_string(), "{bare_json}");
    assert!(
        bare_build_info.stderr.is_empty(),
        "bare --print-build-info must not read or warn on user config: {:?}",
        String::from_utf8_lossy(&bare_build_info.stderr)
    );

    // 2. --version succeeds cleanly.
    let version = invoke(root, &["--version"]);
    assert!(version.status.success(), "{version:?}");
    assert!(
        String::from_utf8_lossy(&version.stdout).contains("fn64"),
        "{version:?}"
    );

    // 3. `doctor --json` succeeds cleanly.
    let health = report(root, &["doctor", "--json"], true);
    assert_eq!(health["relay"], "skipped");
    assert_eq!(health["binary_sha256"].as_str().unwrap().len(), 64);

    // 4. --print-config falls back to defaults without panicking or clobbering disk.
    let print_cfg = invoke(root, &["--print-config"]);
    assert!(print_cfg.status.success(), "{print_cfg:?}");
    let stderr = String::from_utf8_lossy(&print_cfg.stderr);
    assert!(stderr.contains("WARNING"), "expected warning on stderr: {stderr}");
    let parsed_default: toml::Table =
        toml::from_str(std::str::from_utf8(&print_cfg.stdout).unwrap()).unwrap();
    assert!(parsed_default.contains_key("audio"));
    assert!(parsed_default.contains_key("video"));

    // Corrupt user config on disk must stay byte-for-byte untouched.
    assert_eq!(fs::read_to_string(&cfg_path).unwrap(), garbage);

    // 5. Realistic legacy config with all 13 keys + unknown future keys works end-to-end.
    let sha = "a".repeat(64);
    let legacy = format!(
        r#"
future-top-key = "ignored"

[audio]
volume = 0.6
latency-preset = "safe"
removed-audio-flag = true

[video]
overscan = 3
anisotropic-filtering = "16x"
color-32bit = "on"
crop-inset-px = 0
geometry-precision = "standard"
instant-replay = false
motion-interpolation = "guarded-3d"
present-mode = "auto"
remaster-lighting = "subtle"
solo-screen-crop = "off"
texture-filter = "authentic"
ui-scale = "couch"
widescreen-mode = "classic"
future-video-knob = "keep-booting"

[game."{sha}"]
camera = "widescreen"
future-game-knob = 1
"#
    );
    fs::write(&cfg_path, &legacy).unwrap();

    let legacy_build_info = report(root, &["--print-build-info"], true);
    assert!(legacy_build_info["version"].is_string());

    let legacy_doctor = report(root, &["doctor", "--json"], true);
    assert_eq!(legacy_doctor["relay"], "skipped");

    let legacy_print_cfg = invoke(root, &["--print-config"]);
    assert!(legacy_print_cfg.status.success(), "{legacy_print_cfg:?}");
    let legacy_stderr = String::from_utf8_lossy(&legacy_print_cfg.stderr);
    assert!(
        legacy_stderr.contains("future-top-key")
            && legacy_stderr.contains("audio.removed-audio-flag")
            && legacy_stderr.contains("video.future-video-knob")
            && legacy_stderr.contains(&format!("game.{sha}.future-game-knob")),
        "expected ignored keys warning on stderr: {legacy_stderr}"
    );
    let legacy_stdout: toml::Table =
        toml::from_str(std::str::from_utf8(&legacy_print_cfg.stdout).unwrap()).unwrap();
    assert_eq!(legacy_stdout["video"]["overscan"].as_integer(), Some(3));
    assert_eq!(
        legacy_stdout["video"]["widescreen-mode"].as_str(),
        Some("classic")
    );
    assert_eq!(
        legacy_stdout["audio"]["latency-preset"].as_str(),
        Some("safe")
    );

    // 6. Empty [netplay], unknown-only [netplay], [game.defaults], and uppercase
    //    [game.<SHA256>] all succeed cleanly at startup (`--print-config` exit 0).
    let upper_sha = "A1B2C3D4".repeat(8);
    let lower_sha = upper_sha.to_ascii_lowercase();
    for (label, cfg_text, expected_stderr) in [
        ("empty netplay", "[netplay]\n".to_owned(), ""),
        (
            "unknown-only netplay",
            "[netplay]\nrelay-urll = \"ws://local\"\n".to_owned(),
            "netplay.relay-urll",
        ),
        (
            "uppercase sha and game.defaults",
            format!(
                "[game.defaults]\noverscan = 9\n[game.\"{upper_sha}\"]\ncamera = \"widescreen\"\noverscan = 4\n"
            ),
            "ignoring invalid [game.\"defaults\"]",
        ),
    ] {
        fs::write(&cfg_path, &cfg_text).unwrap();
        let out = invoke(root, &["--print-config"]);
        assert!(out.status.success(), "{label}: {out:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        if !expected_stderr.is_empty() {
            assert!(
                err.contains(expected_stderr),
                "{label}: expected {expected_stderr:?} in stderr: {err}"
            );
        }
        let printed: toml::Table =
            toml::from_str(std::str::from_utf8(&out.stdout).unwrap()).unwrap();
        if label == "uppercase sha and game.defaults" {
            let game_table = printed["game"].as_table().unwrap();
            assert!(!game_table.contains_key("defaults"));
            assert!(!game_table.contains_key(&upper_sha));
            assert_eq!(game_table[&lower_sha]["overscan"].as_integer(), Some(4));
            assert_eq!(
                game_table[&lower_sha]["camera"].as_str(),
                Some("widescreen")
            );
        }
    }
}

#[test]
fn play_script_cli_fails_fast_on_invalid_inputs_before_opening_window() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let rom = root.join("cart.z64");
    fs::write(&rom, image(7)).unwrap();
    let bad_script = root.join("bad.play.json");
    fs::write(&bad_script, "[]").unwrap();
    let ok_script = root.join("ok.play.json");
    fs::write(&ok_script, "[[0,0,0],[32768,10,-10]]").unwrap();

    // 1. Missing --rom exits with code 2.
    let missing_rom = invoke(root, &["--play-script", ok_script.to_str().unwrap()]);
    assert_eq!(missing_rom.status.code(), Some(2), "{missing_rom:?}");

    // 2. Malformed/empty play script exits with code 2 before creating any GUI window.
    let bad = invoke(
        root,
        &[
            "--rom",
            rom.to_str().unwrap(),
            "--play-script",
            bad_script.to_str().unwrap(),
        ],
    );
    assert_eq!(bad.status.code(), Some(2), "{bad:?}");

    // 3. --fields exceeding script length exits with code 2.
    let too_many = invoke(
        root,
        &[
            "--rom",
            rom.to_str().unwrap(),
            "--play-script",
            ok_script.to_str().unwrap(),
            "--fields",
            "999",
        ],
    );
    assert_eq!(too_many.status.code(), Some(2), "{too_many:?}");

    // 4. --play-report pointing at --play-script is refused without clobbering the script.
    let clobber = invoke(
        root,
        &[
            "--rom",
            rom.to_str().unwrap(),
            "--play-script",
            ok_script.to_str().unwrap(),
            "--play-report",
            ok_script.to_str().unwrap(),
        ],
    );
    assert_eq!(clobber.status.code(), Some(2), "{clobber:?}");
    assert_eq!(
        fs::read_to_string(&ok_script).unwrap(),
        "[[0,0,0],[32768,10,-10]]"
    );
}
