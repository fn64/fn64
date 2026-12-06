//! Links `tests/c_smoke/smoke.c` against the `fn64-abi` staticlib and runs
//! it, proving the extern "C" symbols this crate exports actually link and
//! callable exactly the way N64Recomp-generated `RecompiledFuncs/*.c` would
//! call them -- see `docs/DESIGN.md` section 1's "fn64-abi is deliberately
//! dumb" framing: this test is the mechanical check that the ABI-SURFACE.md
//! shape is honored, independent of any behavior.
//!
//! Deliberately shells out to the system C/C++ compilers rather than adding a
//! build-time dependency: one plain-C ABI caller and one generated-C-shaped
//! C++ MMIO-proxy caller compile only when this integration test runs.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The system libraries a bare `cc`/`c++` link against `libfn64_abi.a` must
/// name, straight from the compiler.
///
/// A staticlib archive records no dependency libs of its own: the
/// `cargo:rustc-link-lib` directives its crates emit apply only when *rustc*
/// drives the link, so a plain `cc a.c lib.a` has to repeat every transitive
/// system dep. That set is platform-specific (CoreAudio frameworks on macOS,
/// ALSA + libm on Linux) and it grows whenever a dependency does -- hardcoding
/// it per-OS means discovering each addition as a link failure.
///
/// `rustc --print native-static-libs` reports exactly that set for the current
/// target, so ask rather than guess -- but only when it answers. `cargo rustc`
/// emits the note only if it actually invokes rustc, and `find_staticlib()`
/// has just built the same lib, so a fresh unit makes cargo skip straight to
/// "Finished" with nothing on stderr. Fall back to the last known-good set for
/// the platform rather than failing the test over a cache state.
fn native_static_libs(build: &NestedBuild) -> Vec<String> {
    const MACOS_FALLBACK: &str = "-framework AudioToolbox -framework CoreAudio \
         -framework Foundation -framework CoreFoundation -lSystem -lobjc -liconv -lc -lm";
    const LINUX_FALLBACK: &str = "-lasound -lgcc_s -lutil -lrt -lpthread -lm -ldl -lc";

    let mut cargo = build.cargo("rustc");
    cargo.arg("--lib");
    cargo.args(["--", "--print", "native-static-libs"]);
    let out = cargo
        .output()
        .expect("spawn cargo rustc --print native-static-libs");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let reported = stderr
        .lines()
        .find_map(|l| l.trim().strip_prefix("note: native-static-libs:"))
        .map(str::to_string);
    let line = reported.unwrap_or_else(|| {
        if cfg!(target_os = "macos") {
            MACOS_FALLBACK.to_string()
        } else {
            LINUX_FALLBACK.to_string()
        }
    });
    let line = line.as_str();
    // Deduplicate while preserving order: rustc repeats entries (e.g. -lSystem,
    // -framework Foundation), and a repeated `-framework` would otherwise pair
    // with the wrong following token.
    let mut seen = Vec::new();
    let tokens: Vec<&str> = line.split_whitespace().collect();
    let mut index = 0;
    while index < tokens.len() {
        let entry = if tokens[index] == "-framework" && index + 1 < tokens.len() {
            index += 2;
            vec![tokens[index - 2].to_string(), tokens[index - 1].to_string()]
        } else {
            index += 1;
            vec![tokens[index - 1].to_string()]
        };
        if !seen.contains(&entry) {
            seen.push(entry);
        }
    }
    seen.into_iter().flatten().collect()
}

/// The target dir, profile, and features of the `cargo test` invocation that
/// built this executable, so the nested staticlib build reuses its units
/// instead of building a second, differently-configured copy.
struct NestedBuild {
    target_dir: PathBuf,
    profile: String,
}

impl NestedBuild {
    fn current() -> Self {
        // `cargo --target-dir ... test` does not export CARGO_TARGET_DIR to the
        // test process, so an unqualified nested build would silently use the
        // workspace default. CARGO_TARGET_TMPDIR is baked in at compile time
        // as `<target-dir>/tmp`, independent of where Cargo lays out units.
        let tmpdir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        let target_dir = tmpdir
            .parent()
            .unwrap_or_else(|| panic!("CARGO_TARGET_TMPDIR {tmpdir:?} has no parent"))
            .to_path_buf();
        let exe = std::env::current_exe().expect("current_exe");
        let profile = profile_dir_name(&exe)
            .unwrap_or_else(|| panic!("unrecognized cargo test executable layout: {exe:?}"))
            .to_string();
        Self {
            target_dir,
            profile,
        }
    }

    fn cargo(&self, subcommand: &str) -> Command {
        let mut cargo = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
        cargo
            .args([subcommand, "-p", "fn64-abi", "--target-dir"])
            .arg(&self.target_dir);
        match self.profile.as_str() {
            "debug" => {}
            "release" => {
                cargo.arg("--release");
            }
            custom => {
                cargo.args(["--profile", custom]);
            }
        }
        let mut features = Vec::new();
        if cfg!(feature = "recomp-rs") {
            features.push("recomp-rs");
        }
        if cfg!(feature = "dynamic-mapped-runtime") {
            features.push("dynamic-mapped-runtime");
        }
        if !features.is_empty() {
            cargo.args(["--features", &features.join(",")]);
        }
        cargo
    }
}

/// The profile output directory name for a cargo-built test executable.
///
/// Cargo's legacy layout puts it at `<dir>/<profile>/deps/<exe>`; the
/// per-unit build-dir layout at
/// `<dir>/<profile>/build/<package>/<unit-hash>/out/<exe>`. Any other shape
/// returns `None` rather than guessing a profile.
fn profile_dir_name(exe: &Path) -> Option<&str> {
    let names: Vec<&str> = exe
        .ancestors()
        .skip(1)
        .map_while(|dir| dir.file_name().and_then(|name| name.to_str()))
        .collect();
    match names.as_slice() {
        ["deps", profile, ..] => Some(profile),
        ["out", _unit_hash, _package, "build", profile, ..] => Some(profile),
        _ => None,
    }
}

/// Builds the `fn64-abi` staticlib and returns the archive path Cargo itself
/// reports for it.
///
/// A prior archive can exist while `cargo test` has rebuilt only the
/// test/rlib units, and the per-unit layout keeps one hashed
/// `libfn64_abi-<hash>.a` per unit configuration without uplifting it, so
/// neither a fixed filename nor a directory glob identifies the current
/// archive. The nested build refreshes it unconditionally and Cargo's
/// `compiler-artifact` message names exactly the file it produced or
/// verified fresh.
fn find_staticlib(build: &NestedBuild) -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let mut cargo = build.cargo("build");
    cargo.args(["--lib", "--message-format=json-render-diagnostics"]);
    cargo.stderr(std::process::Stdio::inherit());
    let out = cargo
        .output()
        .expect("spawn cargo build -p fn64-abi for the staticlib");
    assert!(out.status.success(), "cargo build -p fn64-abi failed");
    let stdout = String::from_utf8(out.stdout).expect("UTF-8 cargo JSON messages");
    let archives = staticlib_artifacts(&stdout, &manifest);
    match archives.as_slice() {
        [archive] => {
            assert!(
                archive.is_file(),
                "cargo reported missing archive {archive:?}"
            );
            archive.clone()
        }
        _ => panic!(
            "expected exactly one fn64-abi staticlib in cargo's artifact messages \
             for {manifest:?}, found {archives:?}"
        ),
    }
}

/// The `.a` filenames from `compiler-artifact` messages whose manifest is
/// `manifest`.
///
/// Matches fields textually instead of pulling a JSON dependency into this
/// test: Cargo emits one compact object per line with these keys, and a
/// string carrying an escape this reader does not decode panics instead of
/// yielding a wrong path.
fn staticlib_artifacts(messages: &str, manifest: &Path) -> Vec<PathBuf> {
    let manifest = manifest.to_str().expect("UTF-8 manifest path");
    let mut archives = Vec::new();
    for line in messages.lines() {
        if json_string_field(line, "reason").as_deref() != Some("compiler-artifact")
            || json_string_field(line, "manifest_path").as_deref() != Some(manifest)
        {
            continue;
        }
        let Some(filenames) = json_string_array_field(line, "filenames") else {
            panic!("compiler-artifact message without filenames: {line}");
        };
        archives.extend(
            filenames
                .into_iter()
                .filter(|name| name.ends_with(".a"))
                .map(PathBuf::from),
        );
    }
    archives
}

fn json_string_field(line: &str, key: &str) -> Option<String> {
    let rest = &line[line.find(&format!("\"{key}\":\""))? + key.len() + 4..];
    Some(json_string_body(rest).0)
}

fn json_string_array_field(line: &str, key: &str) -> Option<Vec<String>> {
    let mut rest = &line[line.find(&format!("\"{key}\":["))? + key.len() + 4..];
    let mut items = Vec::new();
    loop {
        rest = rest.trim_start_matches(',');
        if rest.starts_with(']') {
            return Some(items);
        }
        let body = rest
            .strip_prefix('"')
            .unwrap_or_else(|| panic!("non-string element in \"{key}\": {line}"));
        let (item, consumed) = json_string_body(body);
        items.push(item);
        rest = &body[consumed..];
    }
}

/// Decodes a JSON string body that starts just after its opening quote,
/// returning the value and the byte length consumed through the closing quote.
fn json_string_body(body: &str) -> (String, usize) {
    let mut value = String::new();
    let mut chars = body.char_indices();
    while let Some((index, ch)) = chars.next() {
        match ch {
            '"' => return (value, index + 1),
            '\\' => match chars.next() {
                Some((_, '"')) => value.push('"'),
                Some((_, '\\')) => value.push('\\'),
                Some((_, '/')) => value.push('/'),
                other => panic!("unsupported JSON escape {other:?} in {body}"),
            },
            ch => value.push(ch),
        }
    }
    panic!("unterminated JSON string: {body}");
}

#[test]
fn profile_dir_name_reads_legacy_and_per_unit_layouts() {
    assert_eq!(
        profile_dir_name(Path::new("/t/release/deps/c_smoke-0123abcd")),
        Some("release")
    );
    assert_eq!(
        profile_dir_name(Path::new(
            "/t/release/build/fn64-abi/bd75a04b6e8bc69d/out/c_smoke-bd75a04b6e8bc69d"
        )),
        Some("release")
    );
    assert_eq!(
        profile_dir_name(Path::new(
            "/t/fast-ci/build/fn64-abi/0011223344556677/out/c_smoke-0011223344556677"
        )),
        Some("fast-ci")
    );
    // The pre-fix derivation took `exe.parent()^2` as the profile, which in
    // the per-unit layout names the package directory instead.
    assert_eq!(
        profile_dir_name(Path::new("/t/release/build/fn64-abi/h/c_smoke")),
        None
    );
    assert_eq!(profile_dir_name(Path::new("/t/release/c_smoke")), None);
}

#[test]
fn staticlib_artifacts_take_cargo_reported_archive_for_this_manifest_only() {
    let manifest = Path::new("/w/crates/fn64-abi/Cargo.toml");
    let messages = concat!(
        r#"{"reason":"compiler-artifact","package_id":"path+file:///w/crates/fn64-audio#0.1.0","manifest_path":"/w/crates/fn64-audio/Cargo.toml","target":{"kind":["lib"]},"filenames":["/t/release/build/fn64-audio/aa/out/libfn64_audio-aa.rlib"],"fresh":true}"#,
        "\n",
        r#"{"reason":"build-script-executed","package_id":"path+file:///w/crates/fn64-abi#0.1.0","linked_libs":[],"out_dir":"/t/x"}"#,
        "\n",
        r#"{"reason":"compiler-artifact","package_id":"path+file:///w/crates/fn64-abi#0.1.0","manifest_path":"/w/crates/fn64-abi/Cargo.toml","target":{"kind":["lib","staticlib"]},"filenames":["/t/release/build/fn64-abi/13/out/libfn64_abi-13.rlib","/t/release/build/fn64-abi/13/out/libfn64_abi-13.a"],"executable":null,"fresh":false}"#,
        "\n",
        r#"{"reason":"build-finished","success":true}"#,
        "\n",
    );
    assert_eq!(
        staticlib_artifacts(messages, manifest),
        vec![PathBuf::from(
            "/t/release/build/fn64-abi/13/out/libfn64_abi-13.a"
        )]
    );
    let legacy = r#"{"reason":"compiler-artifact","manifest_path":"/w/crates/fn64-abi/Cargo.toml","filenames":["/t/debug/libfn64_abi.rlib","/t/debug/libfn64_abi.a"],"fresh":true}"#;
    assert_eq!(
        staticlib_artifacts(legacy, manifest),
        vec![PathBuf::from("/t/debug/libfn64_abi.a")]
    );
    let escaped = r#"{"reason":"compiler-artifact","manifest_path":"/w/crates/fn64-abi/Cargo.toml","filenames":["/t/a \"q\"\\b/libfn64_abi.a"]}"#;
    assert_eq!(
        staticlib_artifacts(escaped, manifest),
        vec![PathBuf::from(r#"/t/a "q"\b/libfn64_abi.a"#)]
    );
}

#[test]
fn c_caller_links_and_runs_against_fn64_abi_staticlib() {
    let build = NestedBuild::current();
    let staticlib = find_staticlib(&build);
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let smoke_c = manifest_dir.join("tests/c_smoke/smoke.c");
    let out_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    let out_bin = out_dir.join("fn64_abi_c_smoke");

    // fn64-abi statically links fn64-audio's cpal dependency (the real
    // CpalBackend, see fn64-audio's crate doc), so the link pulls in the host
    // audio stack and libm on top of plain libc. System libs must follow the
    // archive on the command line: GNU ld resolves left to right.
    let native_libs = native_static_libs(&build);

    let mut cc = Command::new("cc");
    cc.arg(&smoke_c).arg(&staticlib).arg("-o").arg(&out_bin);
    cc.args(&native_libs);
    let compile = cc
        .output()
        .expect("failed to invoke cc -- is a C toolchain installed?");

    assert!(
        compile.status.success(),
        "cc failed to compile+link smoke.c against {:?}:\nstdout: {}\nstderr: {}",
        staticlib,
        String::from_utf8_lossy(&compile.stdout),
        String::from_utf8_lossy(&compile.stderr)
    );

    let run = Command::new(&out_bin)
        .output()
        .unwrap_or_else(|e| panic!("failed to execute {:?}: {e}", out_bin));

    assert!(
        run.status.success(),
        "smoke test binary exited non-zero:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );

    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(
        stdout.contains("fn64-abi C smoke test: linked and returned OK"),
        "unexpected smoke test output: {stdout}"
    );

    let proxy_cpp = manifest_dir.join("tests/c_smoke/mmio_proxy.cpp");
    let bridge_include = manifest_dir.join("../fn64-boot-harness/bridge/include");
    let vendor_include = bridge_include.join("vendor");
    let proxy_bin = out_dir.join("fn64_abi_mmio_proxy_smoke");
    let mut cxx = Command::new(std::env::var("CXX").unwrap_or_else(|_| "c++".into()));
    cxx.arg("-std=c++17")
        .arg(&proxy_cpp)
        .arg(&staticlib)
        .arg("-I")
        .arg(&bridge_include)
        .arg("-I")
        .arg(&vendor_include)
        .arg("-o")
        .arg(&proxy_bin);
    cxx.args(&native_libs);
    let proxy_compile = cxx
        .output()
        .expect("failed to invoke C++ compiler for generated-C MMIO proxy smoke");
    assert!(
        proxy_compile.status.success(),
        "C++ compiler failed for MMIO proxy smoke:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&proxy_compile.stdout),
        String::from_utf8_lossy(&proxy_compile.stderr)
    );
    let proxy_run = Command::new(&proxy_bin)
        .output()
        .unwrap_or_else(|error| panic!("failed to execute {:?}: {error}", proxy_bin));
    assert!(
        proxy_run.status.success(),
        "MMIO proxy smoke exited non-zero:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&proxy_run.stdout),
        String::from_utf8_lossy(&proxy_run.stderr)
    );
    assert!(
        String::from_utf8_lossy(&proxy_run.stdout)
            .contains("fn64 generated-C MMIO proxy: live DeviceFabric round-trip OK"),
        "unexpected MMIO proxy output: {}",
        String::from_utf8_lossy(&proxy_run.stdout)
    );
    for argument in [
        "--bad-kuseg",
        "--bad-kseg2",
        "--bad-noncanonical-sparse",
        "--bad-pif-kuseg",
        "--bad-pif-kseg2",
    ] {
        let bad_address = Command::new(&proxy_bin)
            .arg(argument)
            .output()
            .unwrap_or_else(|error| {
                panic!("failed to execute {:?} {argument}: {error}", proxy_bin)
            });
        assert!(
            !bad_address.status.success(),
            "generated-C {argument} access must trap before dereferencing host storage"
        );
        assert!(
            String::from_utf8_lossy(&bad_address.stderr)
                .contains("only zero- or sign-extended KSEG0/KSEG1 are modeled"),
            "generated-C {argument} trap lost its named address diagnostic: {}",
            String::from_utf8_lossy(&bad_address.stderr)
        );
    }
    for argument in [
        "--bad-dword-read",
        "--bad-dword-write",
        "--bad-swl",
        "--bad-swr",
    ] {
        let bad_width = Command::new(&proxy_bin)
            .arg(argument)
            .output()
            .unwrap_or_else(|error| {
                panic!("failed to execute {:?} {argument}: {error}", proxy_bin)
            });
        assert!(
            !bad_width.status.success(),
            "generated-C {argument} must trap before decomposing into word MMIO"
        );
        assert!(
            String::from_utf8_lossy(&bad_width.stderr)
                .contains("RCP SysAD boundary models byte, halfword, and word transactions"),
            "generated-C {argument} trap lost its named width diagnostic: {}",
            String::from_utf8_lossy(&bad_width.stderr)
        );
    }
    for argument in ["--bad-unaligned-word-read", "--bad-unaligned-half-write"] {
        let unaligned = Command::new(&proxy_bin)
            .arg(argument)
            .output()
            .unwrap_or_else(|error| {
                panic!("failed to execute {:?} {argument}: {error}", proxy_bin)
            });
        assert!(
            !unaligned.status.success(),
            "generated-C {argument} must trap before dereferencing host storage"
        );
        assert!(
            String::from_utf8_lossy(&unaligned.stderr).contains("unaligned guest address"),
            "generated-C {argument} trap lost its alignment diagnostic: {}",
            String::from_utf8_lossy(&unaligned.stderr)
        );
    }
}
