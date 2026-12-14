use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;
use sha2::{Digest, Sha256};

#[path = "adapter_source_identity.rs"]
mod adapter_source_identity;

#[path = "../fn64-boot-harness/native_program_identity.rs"]
mod native_program_identity;

const RT64_AUTHORITY_MANIFEST: &str = "../../docs/rt64/rt64-port-authority.json";

#[derive(Deserialize)]
struct Rt64AuthorityManifest {
    schema_version: u32,
    repository: String,
    oracle: Rt64OracleAuthority,
    overlays: Rt64OverlayAuthority,
}

#[derive(Deserialize)]
struct Rt64OracleAuthority {
    commit: String,
    source_id: String,
    status: String,
    license: String,
    license_path: String,
    license_sha256: String,
    gitmodules_sha256: String,
}

#[derive(Deserialize)]
struct Rt64OverlayAuthority {
    default_id: String,
    hfr_id: String,
    source_gates: Vec<Rt64SourceGate>,
}

#[derive(Deserialize)]
struct Rt64SourceGate {
    path: String,
    sha256: String,
}

fn run(command: &mut Command, description: &str) {
    let status = command
        .status()
        .unwrap_or_else(|e| panic!("failed to run {description}: {e}"));
    assert!(status.success(), "{description} failed with {status}");
}

fn find_archives(root: &Path, names: &[&str]) -> Vec<PathBuf> {
    fn visit(dir: &Path, names: &[&str], found: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                visit(&path, names, found);
            } else if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| names.contains(&name))
            {
                found.push(path);
            }
        }
    }

    let mut found = Vec::new();
    visit(root, names, &mut found);
    found
}

fn rt64_source_identity(
    rt64_dir: &Path,
    authority: &Rt64AuthorityManifest,
) -> (String, &'static str) {
    let revision = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(rt64_dir)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|revision| revision.trim().to_owned())
        .filter(|revision| {
            revision.len() == 40 && revision.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
        .unwrap_or_else(|| panic!("RT64 source identity is unavailable; use the exact Git checkout named by {RT64_AUTHORITY_MANIFEST}"));
    assert_eq!(
        revision, authority.oracle.commit,
        "RT64 HEAD does not match the active gated oracle in {RT64_AUTHORITY_MANIFEST}"
    );
    let status = Command::new("git")
        .args(["status", "--porcelain", "--", "."])
        .current_dir(rt64_dir)
        .output()
        .unwrap_or_else(|error| panic!("failed to inspect RT64 source status: {error}"));
    assert!(status.status.success(), "git status failed for RT64 source");
    assert!(
        status.stdout.is_empty(),
        "RT64 source or submodule is dirty; the native oracle requires the exact clean tree named by {RT64_AUTHORITY_MANIFEST}"
    );
    assert_eq!(
        authority.oracle.source_id,
        format!("git:{revision}"),
        "RT64 authority source_id does not match its commit"
    );
    (authority.oracle.source_id.clone(), "git-clean")
}

fn sha256_file(path: &Path) -> String {
    let bytes = std::fs::read(path).unwrap_or_else(|error| {
        panic!("failed to read authority input {}: {error}", path.display())
    });
    let mut digest = Sha256::new();
    digest.update(bytes);
    lowercase_hex(digest.finalize().into())
}

fn load_rt64_authority(manifest_dir: &Path) -> Rt64AuthorityManifest {
    let path = manifest_dir.join(RT64_AUTHORITY_MANIFEST);
    let bytes = std::fs::read(&path)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
    let authority: Rt64AuthorityManifest = serde_json::from_slice(&bytes)
        .unwrap_or_else(|error| panic!("failed to parse {}: {error}", path.display()));
    assert_eq!(
        authority.schema_version, 1,
        "unsupported RT64 authority schema"
    );
    assert_eq!(authority.repository, "https://github.com/rt64/rt64");
    assert_eq!(authority.oracle.status, "active-gated");
    assert_eq!(authority.oracle.license, "MIT");
    authority
}

fn verify_rt64_authority(rt64_dir: &Path, authority: &Rt64AuthorityManifest) {
    assert_eq!(
        sha256_file(&rt64_dir.join(&authority.oracle.license_path)),
        authority.oracle.license_sha256,
        "RT64 root license digest does not match {RT64_AUTHORITY_MANIFEST}"
    );
    assert_eq!(
        sha256_file(&rt64_dir.join(".gitmodules")),
        authority.oracle.gitmodules_sha256,
        "RT64 submodule manifest digest does not match {RT64_AUTHORITY_MANIFEST}"
    );
    for gate in &authority.overlays.source_gates {
        assert_eq!(
            sha256_file(&rt64_dir.join(&gate.path)),
            gate.sha256,
            "RT64 overlay source {} does not match {RT64_AUTHORITY_MANIFEST}",
            gate.path
        );
    }
}

fn produced_archive(out_dir: &Path, name: &str) -> PathBuf {
    let candidates = [
        out_dir.join(format!("lib{name}.a")),
        out_dir.join(format!("{name}.lib")),
    ];
    candidates
        .into_iter()
        .find(|path| path.is_file())
        .unwrap_or_else(|| {
            panic!(
                "synthetic native archive {name} was not produced in {}",
                out_dir.display()
            )
        })
}

fn lowercase_hex(bytes: [u8; 32]) -> String {
    let mut output = String::with_capacity(64);
    for byte in bytes {
        use std::fmt::Write as _;
        write!(&mut output, "{byte:02x}").expect("writing to String cannot fail");
    }
    output
}

fn build_synthetic_native_archives(manifest_dir: &Path) {
    let fixture_dir = manifest_dir.join("fixtures/synthetic_native_archive");
    let generated_source = fixture_dir.join("generated_code.c");
    let bridge_source = fixture_dir.join("section_bridge.c");
    println!("cargo:rerun-if-changed={}", generated_source.display());
    println!("cargo:rerun-if-changed={}", bridge_source.display());

    // The archive bytes are hashed into the checked-in golden fingerprint, so they must not
    // depend on the ambient profile: with debug info on, the object files embed the absolute
    // checkout path and the golden only matched the one path it was produced in (#306).
    cc::Build::new()
        .file(&generated_source)
        .warnings(true)
        .debug(false)
        .compile("fn64_synthetic_generated_code");
    cc::Build::new()
        .file(&bridge_source)
        .warnings(true)
        .debug(false)
        .compile("fn64_synthetic_section_bridge");

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo must set OUT_DIR"));
    let generated_archive = produced_archive(&out_dir, "fn64_synthetic_generated_code");
    let bridge_archive = produced_archive(&out_dir, "fn64_synthetic_section_bridge");
    let generated_bytes = std::fs::read(&generated_archive).unwrap_or_else(|error| {
        panic!(
            "failed to read produced archive {}: {error}",
            generated_archive.display()
        )
    });
    let bridge_bytes = std::fs::read(&bridge_archive).unwrap_or_else(|error| {
        panic!(
            "failed to read produced archive {}: {error}",
            bridge_archive.display()
        )
    });
    let identity = lowercase_hex(native_program_identity::native_program_archives_sha256([
        ("synthetic-generated-code".to_owned(), generated_bytes),
        ("synthetic-section-bridge".to_owned(), bridge_bytes),
    ]));
    println!("cargo:rustc-env=FN64_SYNTHETIC_NATIVE_PROGRAM_SHA256={identity}");
    println!(
        "cargo:rustc-env=FN64_SYNTHETIC_GENERATED_ARCHIVE={}",
        generated_archive.display()
    );
    println!(
        "cargo:rustc-env=FN64_SYNTHETIC_BRIDGE_ARCHIVE={}",
        bridge_archive.display()
    );
}

fn main() {
    println!("cargo:rerun-if-env-changed=FN64_RT64_DIR");
    println!("cargo:rerun-if-env-changed=FN64_RT64_COVERAGE");
    println!("cargo:rerun-if-changed=ffi/CMakeLists.txt");
    println!("cargo:rerun-if-changed=ffi/fn64_rt64_shim.cpp");
    println!("cargo:rerun-if-changed=ffi/fn64_rt64_shim.h");

    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    println!(
        "cargo:rerun-if-changed={}",
        manifest_dir.join(RT64_AUTHORITY_MANIFEST).display()
    );
    for path in adapter_source_identity::adapter_source_paths(&manifest_dir)
        .expect("enumerate fn64 RT64 adapter source inputs")
    {
        println!("cargo:rerun-if-changed={path}");
    }
    let target = env::var("TARGET").expect("Cargo must set TARGET");
    println!("cargo:rustc-env=FN64_SYNTHETIC_NATIVE_TARGET={target}");
    let enabled_features = env::vars_os()
        .filter_map(|(name, _)| {
            name.to_str()
                .and_then(|name| name.strip_prefix("CARGO_FEATURE_"))
                .map(str::to_owned)
        })
        .collect::<Vec<_>>();
    let adapter_source_sha256 = lowercase_hex(
        adapter_source_identity::adapter_source_sha256(&manifest_dir, &target, &enabled_features)
            .expect("hash fn64 RT64 adapter source inputs"),
    );
    println!("cargo:rustc-env=FN64_RT64_ADAPTER_SOURCE_SHA256={adapter_source_sha256}");
    if env::var_os("CARGO_FEATURE_SYNTHETIC_NATIVE_ARCHIVE_EVIDENCE").is_some() {
        build_synthetic_native_archives(&manifest_dir);
    }

    if env::var_os("CARGO_FEATURE_RT64").is_none() {
        return;
    }

    let default_rt64 = manifest_dir.join("../../../no-mercy-recompiled/third_party/rt64");
    let rt64_dir = env::var_os("FN64_RT64_DIR")
        .map(PathBuf::from)
        .unwrap_or(default_rt64)
        .canonicalize()
        .unwrap_or_else(|e| {
            panic!("RT64 source checkout not found ({e}); set FN64_RT64_DIR to its MIT source tree")
        });
    let authority = load_rt64_authority(&manifest_dir);
    let (source_id, source_provenance) = rt64_source_identity(&rt64_dir, &authority);
    verify_rt64_authority(&rt64_dir, &authority);
    println!("cargo:rustc-env=FN64_RT64_SOURCE_ID={source_id}");
    println!("cargo:rustc-env=FN64_RT64_SOURCE_PROVENANCE={source_provenance}");
    let source_overlay_id = if env::var_os("CARGO_FEATURE_HFR_EVIDENCE").is_some() {
        &authority.overlays.hfr_id
    } else {
        &authority.overlays.default_id
    };
    println!("cargo:rustc-env=FN64_RT64_SOURCE_OVERLAY_ID={source_overlay_id}");

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    // RT64's spirv-cross helper redirects its generated files beneath
    // CMAKE_SOURCE_DIR. Configure from an OUT_DIR copy of this tiny wrapper
    // so enabling the feature never writes build products into the checkout.
    let cmake_source = out_dir.join("rt64-cmake-source");
    std::fs::create_dir_all(&cmake_source).expect("create RT64 CMake source wrapper");
    for file in [
        "CMakeLists.txt",
        "fn64_rt64_shim.cpp",
        "fn64_rt64_shim.h",
        "fn64_rt64_raster_ps_overlay.hlsli",
        "fn64_rt64_video_interface.h",
        "fn64_rt64_video_interface_ps.hlsl",
    ] {
        let source = manifest_dir.join("ffi").join(file);
        let destination = cmake_source.join(file);
        std::fs::copy(&source, &destination).unwrap_or_else(|e| {
            panic!(
                "failed to stage {} as {}: {e}",
                source.display(),
                destination.display()
            )
        });
    }
    let build_dir = out_dir.join("rt64-cmake-build");
    std::fs::create_dir_all(&build_dir).expect("create RT64 CMake build directory");

    let mut configure = Command::new("cmake");
    let rt64_coverage = env::var_os("FN64_RT64_COVERAGE").is_some();
    configure
        .arg("-S")
        .arg(&cmake_source)
        .arg("-B")
        .arg(&build_dir)
        .arg(format!("-DFN64_RT64_SOURCE_DIR={}", rt64_dir.display()))
        .arg("-DRT64_STATIC=ON")
        .arg("-DBUILD_SHARED_LIBS=OFF")
        .arg("-DNFD_BUILD_TESTS=OFF")
        .arg("-DNFD_INSTALL=OFF")
        .arg("-DZSTD_BUILD_PROGRAMS=OFF")
        .arg("-DZSTD_BUILD_TESTS=OFF")
        .arg("-DPLUME_BUILD_EXAMPLES=OFF")
        .arg(if rt64_coverage {
            "-DFN64_RT64_COVERAGE=ON"
        } else {
            "-DFN64_RT64_COVERAGE=OFF"
        })
        .arg(if env::var_os("CARGO_FEATURE_HFR_EVIDENCE").is_some() {
            "-DFN64_RT64_HFR_EVIDENCE=ON"
        } else {
            "-DFN64_RT64_HFR_EVIDENCE=OFF"
        })
        .arg(
            if env::var_os("CARGO_FEATURE_SYNTHETIC_F3DEX2_EVIDENCE").is_some() {
                "-DFN64_RT64_SYNTHETIC_F3DEX2_EVIDENCE=ON"
            } else {
                "-DFN64_RT64_SYNTHETIC_F3DEX2_EVIDENCE=OFF"
            },
        )
        .arg(
            if env::var_os("CARGO_FEATURE_SYNTHETIC_S2DEX_EVIDENCE").is_some() {
                "-DFN64_RT64_SYNTHETIC_S2DEX_EVIDENCE=ON"
            } else {
                "-DFN64_RT64_SYNTHETIC_S2DEX_EVIDENCE=OFF"
            },
        )
        .arg("-DCMAKE_BUILD_TYPE=Release");
    run(&mut configure, "RT64 CMake configure");

    let cargo_jobs =
        env::var("NUM_JOBS").expect("Cargo must publish NUM_JOBS to bound the RT64 native build");
    assert!(
        cargo_jobs.parse::<usize>().is_ok_and(|jobs| jobs > 0),
        "Cargo NUM_JOBS must be a positive integer, got {cargo_jobs:?}"
    );
    let mut build = Command::new("cmake");
    build
        .arg("--build")
        .arg(&build_dir)
        .arg("--config")
        .arg("Release")
        .arg("--target")
        .arg("fn64_rt64_shim")
        .arg("--parallel")
        .arg(cargo_jobs);
    run(&mut build, "RT64 static core/HLE build");

    if rt64_coverage {
        assert!(
            target.contains("apple-darwin"),
            "FN64_RT64_COVERAGE currently supports the Metal parity host only"
        );
        let cxx = env::var_os("CXX").unwrap_or_else(|| "clang++".into());
        let resource_dir = Command::new(&cxx)
            .arg("--print-resource-dir")
            .output()
            .unwrap_or_else(|error| panic!("failed to query Clang resource directory: {error}"));
        assert!(
            resource_dir.status.success(),
            "Clang failed to report its resource directory: {}",
            String::from_utf8_lossy(&resource_dir.stderr)
        );
        let profile_dir = PathBuf::from(
            String::from_utf8(resource_dir.stdout)
                .expect("Clang resource directory must be UTF-8")
                .trim(),
        )
        .join("lib/darwin");
        let profile_runtime = profile_dir.join("libclang_rt.profile_osx.a");
        assert!(
            profile_runtime.is_file(),
            "Clang profile runtime is missing at {}; use the same Xcode toolchain for CXX and coverage tools",
            profile_runtime.display()
        );
        println!("cargo:rustc-link-search=native={}", profile_dir.display());
        println!("cargo:rustc-link-lib=static=clang_rt.profile_osx");
    }

    // CMake owns the transitive build graph, while Cargo owns the final link.
    // Publish every directory containing the exact static targets linked by
    // `rt64` plus this crate's shim. No mupen target exists or is built.
    let expected = [
        "libfn64_rt64_shim.a",
        "rt64.a",
        "librt64.a",
        "libre-spirv.a",
        "libnfd.a",
        "libzstd.a",
        "libzstd_static.a",
        "libplume.a",
    ];
    let archives = find_archives(&build_dir, &expected);
    for archive in &archives {
        if let Some(parent) = archive.parent() {
            println!("cargo:rustc-link-search=native={}", parent.display());
        }
    }

    let has = |names: &[&str]| {
        archives.iter().any(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| names.contains(&name))
        })
    };
    // RT64 deliberately removes the conventional `lib` prefix. Copying the
    // archive inside OUT_DIR gives rustc a normal `librt64.a` without
    // modifying or vendoring the sibling source checkout.
    let rt64_archive = archives
        .iter()
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name == "rt64.a" || name == "librt64.a")
        })
        .expect("CMake did not produce the static RT64 core library");
    let cargo_rt64 = out_dir.join("librt64.a");
    std::fs::copy(rt64_archive, &cargo_rt64).unwrap_or_else(|e| {
        panic!(
            "failed to stage {} as {}: {e}",
            rt64_archive.display(),
            cargo_rt64.display()
        )
    });
    println!("cargo:rustc-link-search=native={}", out_dir.display());

    // Static archive order is significant: the shim references RT64, and
    // RT64 references the four libraries that follow it.
    for (names, link_name) in [
        (&["libfn64_rt64_shim.a"][..], "fn64_rt64_shim"),
        (&["librt64.a", "rt64.a"][..], "rt64"),
        (&["libre-spirv.a"][..], "re-spirv"),
        (&["libnfd.a"][..], "nfd"),
        (&["libzstd.a", "libzstd_static.a"][..], "zstd"),
        (&["libplume.a"][..], "plume"),
    ] {
        assert!(
            link_name == "rt64" || has(names),
            "CMake did not produce expected static library {names:?}"
        );
        println!("cargo:rustc-link-lib=static={link_name}");
    }

    let sdl_libdir = Command::new("pkg-config")
        .args(["--variable=libdir", "sdl2"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|path| path.trim().to_string())
        .filter(|path| !path.is_empty())
        .expect("pkg-config could not locate SDL2's library directory");
    println!("cargo:rustc-link-search=native={sdl_libdir}");

    let target = env::var("TARGET").unwrap();
    if target.contains("apple-darwin") {
        println!("cargo:rustc-link-lib=dylib=c++");
        println!("cargo:rustc-link-lib=dylib=SDL2");
        for framework in [
            "AppKit",
            "Cocoa",
            "CoreFoundation",
            "CoreGraphics",
            "Foundation",
            "IOKit",
            "Metal",
            "QuartzCore",
            "UniformTypeIdentifiers",
        ] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
    } else if target.contains("linux") {
        println!("cargo:rustc-link-lib=dylib=stdc++");
        println!("cargo:rustc-link-lib=dylib=SDL2");
        for lib in ["X11", "Xrandr", "dl", "pthread"] {
            println!("cargo:rustc-link-lib=dylib={lib}");
        }
        // RT64's static archive carries src/contrib/nativefiledialog-extended,
        // whose Linux backend (nfd_gtk.cpp) calls GTK 3 directly. The macOS
        // block above links the AppKit frameworks the same code needs there;
        // on Linux the exact library set (gtk-3, gdk-3, gobject, glib, ...)
        // comes from pkg-config so it tracks the installed GTK.
        for lib in pkg_config_link_libs("gtk+-3.0") {
            println!("cargo:rustc-link-lib=dylib={lib}");
        }
    }
}

/// The `-l` names `pkg-config --libs-only-l <package>` reports, without the
/// `-l` prefix. Fails loudly when the package is missing: a silent empty list
/// would only move the failure to an undefined-symbol link error.
fn pkg_config_link_libs(package: &str) -> Vec<String> {
    let output = Command::new("pkg-config")
        .args(["--libs-only-l", package])
        .output()
        .unwrap_or_else(|e| panic!("failed to run pkg-config for {package}: {e}"));
    assert!(
        output.status.success(),
        "pkg-config could not resolve {package}: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    String::from_utf8(output.stdout)
        .expect("pkg-config output is UTF-8")
        .split_whitespace()
        .filter_map(|flag| flag.strip_prefix("-l").map(str::to_owned))
        .collect()
}
