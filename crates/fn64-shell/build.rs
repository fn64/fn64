//! fn64-shell build script: OPTIONALLY links a game.
//!
//! fn64-shell is a member of the main fn64 workspace, so `cargo build
//! --workspace` (with ZERO game content, per `fn64/README.md`'s "no game
//! content ships in this repo" rule) MUST succeed. Therefore this script is
//! a **no-op unless `RECOMPILED_DIR` is set**: with no game env, the shell
//! compiles to a binary that boots a ROM supplied at runtime
//! (`cfg(fn64_runtime_rom)`, from the default `runtime-rom` feature). Without
//! that feature it prints intake instructions and exits.
//!
//! When `RECOMPILED_DIR`/`RECOMP_H_DIR`/`ROM` ARE set (the exact same
//! contract as `examples/oot-boot/build.rs` -- see that file's module doc
//! for the byte-cited rationale on each), this compiles the out-of-tree,
//! game-derived `RecompiledFuncs/*.c` + `fn64-boot-harness`'s shared
//! `bridge/section_bridge.c` glue into a static lib, exactly as oot-boot does, and
//! emits `cargo:rustc-cfg=fn64_game_linked` so the shared harness FFI and its
//! live boot/window loop are compiled in. Without that cfg, the binary has no
//! game symbols to link against and falls back to the intake-instructions
//! path -- no unresolved-symbol link error, no game content required.
//!
//! ## Required environment variables (only when linking a game)
//!
//! - `RECOMPILED_DIR` -- dir with the N64Recomp-generated `RecompiledFuncs/
//!   *.c`, `recomp_overlays.inl`, `recomp.h`, `funcs.h` (e.g.
//!   `aki-recomp/games/OOTU/RecompiledFuncs`).
//! - `RECOMP_H_DIR` -- OPTIONAL. N64Recomp's MIT `recomp.h` is vendored at
//!   `fn64-boot-harness/bridge/include/vendor/`; set this only to build
//!   against a different fork. (`librecomp/sections.h` is fn64's own
//!   clean-room header, not N64Recomp's -- it never came from there.)
//! - `ROM` -- canonical big-endian `.z64` image for the linked title. Read at
//!   build time only to compute its SHA-256 digest for `TitleManifest` (zero
//!   ROM bytes or header strings enter the compiled binary).
//!
//! ## Optional manifest environment variables (only when linking a game)
//!
//! - `FN64_APP_TITLE` -- player-facing title baked into `TitleManifest::title`
//!   (falls back to `"N64 Game <sha8>"`, never to ROM header bytes).
//! - `FN64_BOOT_CONTEXT` -- path to the title's `fn64.boot-context.v1` JSON;
//!   when set at build time, its SHA-256 is pinned into `TitleManifest`.
//! - `FN64_SAVE_TYPE` -- cartridge save chip (`none`, `eeprom4k`, `eeprom16k`,
//!   `sram`, `flash`; defaults to `sram`; rejects `cpak` because Controller Pak
//!   lives on SI/PIF rather than cartridge PI domain 2).
//! - `FN64_TV_STANDARD` -- `ntsc` (default), `pal`, or `mpal`.
//! - `FN64_CART_HANDLE_VRAM` -- optional explicit hex `__CartRomHandle` address
//!   pinned into `TitleManifest::cart_handle_vram` (runtime disagrees -> trap).
//! - `FN64_RESIDENT_SECTIONS` -- optional explicit resident section count
//!   pinned into `TitleManifest::resident_sections` (runtime disagrees -> trap).
//! - `FN64_PORT_COUNT` -- active controller port count `1..=4` (default `4`).
//! - `FN64_ROM_TRANSFORM` -- closed retail-linker eligibility tag: `identity`
//!   or `ineligible` (default: `identity` on `rs` lane, `ineligible` on C lane).

use sha2::{Digest, Sha256};
use std::env;
use std::path::{Path, PathBuf};

#[path = "../fn64-boot-harness/build_support.rs"]
mod build_support;

#[path = "windows_icon_res.rs"]
mod windows_icon_res;

type ColdLookup = fn(&[u8], &str, &[u8], &str) -> String;

pub fn main() {
    build(None);
}

pub fn build(cold: Option<ColdLookup>) {
    // Portable builds have no native cache stamp. Watch the worktree HEAD
    // and its branch ref so incremental reports still identify the build.
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git").args(args).output().ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
    };
    if let Some(revision) = git(&["rev-parse", "--verify", "HEAD"]) {
        println!("cargo:rustc-env=FN64_BUILD_SHA={revision}");
        for name in [
            Some("HEAD".to_owned()),
            git(&["symbolic-ref", "-q", "HEAD"]),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(path) = git(&["rev-parse", "--git-path", &name]) {
                let path = Path::new(&path);
                if path.is_file() {
                    println!("cargo:rerun-if-changed={}", path.display());
                } else {
                    // A packed branch has no loose ref yet. Watch both the
                    // packed value and the directory where a commit creates it.
                    if let Some(dir) = path.ancestors().find(|entry| entry.is_dir()) {
                        println!("cargo:rerun-if-changed={}", dir.display());
                    }
                    if let Some(packed) = git(&["rev-parse", "--git-path", "packed-refs"]) {
                        if Path::new(&packed).is_file() {
                            println!("cargo:rerun-if-changed={packed}");
                        }
                    }
                }
            }
        }
    }
    println!("cargo:rerun-if-env-changed=RECOMPILED_DIR");
    println!("cargo:rerun-if-env-changed=RECOMP_H_DIR");
    println!("cargo:rerun-if-env-changed=ROM");
    println!("cargo:rerun-if-env-changed=FN64_RECOMP");
    println!("cargo:rerun-if-env-changed=RECOMP_RS_HOST_LOOKUP");
    println!("cargo:rerun-if-env-changed=RECOMP_RS_PROFILE");
    println!("cargo:rerun-if-env-changed=RECOMP_RS_VIDEO_PROFILE");
    println!("cargo:rustc-check-cfg=cfg(fn64_widescreen_profile)");
    println!("cargo:rerun-if-env-changed=FN64_APP_TITLE");
    println!("cargo:rerun-if-env-changed=FN64_BOOT_CONTEXT");
    println!("cargo:rerun-if-env-changed=FN64_SAVE_TYPE");
    println!("cargo:rerun-if-env-changed=FN64_TV_STANDARD");
    println!("cargo:rerun-if-env-changed=FN64_CART_HANDLE_VRAM");
    println!("cargo:rerun-if-env-changed=FN64_RESIDENT_SECTIONS");
    println!("cargo:rerun-if-env-changed=FN64_PORT_COUNT");
    println!("cargo:rerun-if-env-changed=FN64_ROM_TRANSFORM");
    emit_app_title();
    emit_windows_app_icon_resource();
    // Declared so a clean `#[cfg(fn64_game_linked)]` doesn't warn as an
    // unexpected cfg under `-Wunexpected_cfgs` (Rust 1.80+ lint).
    // The standalone manifests compile shared sources with a subset of these features.
    println!(
        r#"cargo:rustc-check-cfg=cfg(feature, values("play-recording", "runtime-rom", "rt64", "wasm-extensions"))"#
    );
    println!("cargo:rustc-check-cfg=cfg(fn64_game_linked)");
    println!("cargo:rustc-check-cfg=cfg(fn64_runtime_rom)");
    println!("cargo:rustc-check-cfg=cfg(fn64_cpu_runtime)");
    println!("cargo:rustc-check-cfg=cfg(fn64_cold_host_lookup)");

    // FN64_RECOMP=rs (same contract as the harnesses' own build.rs): the game
    // comes from the linked emitted typed-Rust crate (the rs manifest at
    // crates/fn64-shell/rs/), so there is no C to compile -- ROM is still
    // required at runtime. Only the rs manifest carries the rs deps, so
    // this branch is unreachable from the plain workspace build.
    if env::var("FN64_RECOMP").as_deref() == Ok("rs") {
        let rom_path = required_env(
            "ROM",
            "Point it at the canonical big-endian image used to emit the Rust crate.",
        );
        if cold.is_some() {
            assert!(
                env::var_os("FN64_RESIDENT_SECTIONS").is_none_or(|v| v == "3"),
                "cold shell: expected three resident sections"
            );
            for name in [
                "RECOMP_RS_HOST_LOOKUP",
                "RECOMP_RS_VIDEO_PROFILE",
                "RECOMP_RS_PROFILE",
                "FN64_CART_HANDLE_VRAM",
                "RECOMPILED_DIR",
            ] {
                assert!(
                    env::var_os(name).is_none(),
                    "cold shell: assisted input {name} is not allowed"
                );
            }
            assert!(
                env::var_os("FN64_ROM_TRANSFORM").is_none_or(|v| v == "identity"),
                "cold shell: required transform is unsupported"
            );
        }
        let out_dir = PathBuf::from(env::var("OUT_DIR").expect("Cargo must provide OUT_DIR"));
        let mut video_profile_id: Option<String> = None;
        if let Some(source) = env::var_os("RECOMP_RS_VIDEO_PROFILE") {
            let path = PathBuf::from(source)
                .canonicalize()
                .expect("resolve RECOMP_RS_VIDEO_PROFILE");
            assert!(
                path.is_file(),
                "video profile must be a Rust module: {}",
                path.display()
            );
            println!("cargo:rerun-if-changed={}", path.display());
            let children = path.with_extension("");
            if children.is_dir() {
                println!("cargo:rerun-if-changed={}", children.display());
            }
            let profile_sha = extract_profile_rom_sha256(&path).unwrap_or_else(|| {
                panic!(
                    "fn64-shell build.rs: RECOMP_RS_VIDEO_PROFILE {} did not declare a valid \
                     `pub const ROM_SHA256: &str = \"<64-hex>\";` constant",
                    path.display()
                )
            });
            video_profile_id = Some(profile_sha);
            std::fs::write(
                out_dir.join("video_profile_module.rs"),
                format!("#[path = {path:?}] mod widescreen_profile;"),
            )
            .expect("stage video profile path");
            println!("cargo:rustc-cfg=fn64_widescreen_profile");
        }
        if cold.is_none() {
            stage_assisted_lookup(&out_dir);
        } else {
            println!("cargo:rustc-cfg=fn64_cold_host_lookup");
        }
        println!("cargo:rustc-cfg=fn64_cpu_runtime");
        println!("cargo:rustc-cfg=fn64_game_linked");
        emit_linked_title_manifest(&out_dir, &rom_path, video_profile_id.as_deref(), true, cold);
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("Cargo must provide OUT_DIR"));
    let Some(recompiled_dir) = env::var_os("RECOMPILED_DIR").map(PathBuf::from) else {
        // No game env: the content-free path, and the state every
        // `cargo build --workspace` in a content-free checkout sees. The
        // `runtime-rom` feature boots a user's ROM through `fn64-session`.
        emit_unlinked_title_manifest(&out_dir);
        if env::var_os("CARGO_FEATURE_RUNTIME_ROM").is_some() {
            println!("cargo:rustc-cfg=fn64_runtime_rom");
        } else {
            println!(
                "cargo:warning=fn64-shell: RECOMPILED_DIR unset and feature `runtime-rom` off -- \
                 building the shell WITHOUT a way to run a game (it will print intake \
                 instructions and exit)."
            );
        }
        return;
    };

    // recomp.h is MIT (N64Recomp, (c) 2024 Wiseguy) and contains no game
    // content, so it is vendored in-tree -- see ROADMAP H1. RECOMP_H_DIR still
    // overrides, for building against a different fork.
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let bridge_dir = manifest_dir.join("../fn64-boot-harness/bridge");
    let recomp_h_dir = env::var("RECOMP_H_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| bridge_dir.join("include/vendor"));
    // ROM validated here so a missing ROM fails fast and feeds the compiled
    // TitleManifest digest.
    let rom_path = required_env(
        "ROM",
        "Point it at the decomp's OWN decompressed build-output z64 -- NOT the retail \
         compressed cartridge image.",
    );

    if !recompiled_dir.join("recomp_overlays.inl").exists() {
        panic!(
            "fn64-shell build.rs: RECOMPILED_DIR={} does not contain recomp_overlays.inl -- \
             expected the directory N64Recomp emitted the game's RecompiledFuncs/*.c into.",
            recompiled_dir.display()
        );
    }
    if !recomp_h_dir.join("recomp.h").exists() {
        panic!(
            "fn64-shell build.rs: no recomp.h at {} -- the vendored copy ships in this repo \
             (MIT, see LICENSE-N64Recomp beside it); set RECOMP_H_DIR only to override it.",
            recomp_h_dir.display()
        );
    }

    // Generated sources use C++ only for fn64's MEM_W lvalue proxy; the
    // emitted program remains N64Recomp's C ABI and has no warning hygiene.
    let mut build = cc::Build::new();
    build
        .cpp(true)
        // The shared bridge include comes FIRST: its clean-room sections.h
        // must shadow any real (GPL-3.0) librecomp header on the path.
        .include(bridge_dir.join("include"))
        .include(&recompiled_dir)
        .include(&recomp_h_dir)
        .flag("-include")
        .flag("fn64_mmio_proxy.h")
        .flag_if_supported("-std=c++17")
        .flag_if_supported("-Wno-everything")
        .warnings(false);

    // A generic shell cannot carry a title-name opt-in, but it also cannot
    // skip a corpus's proven answer-key-split epilogue. The shared preparer
    // enables its section-local mend only when the generated instruction
    // shapes prove that split; ordinary adjacent functions remain untouched.
    let (cxx_sources, jump_snapshot_count, prototype_count, fallthrough_count) =
        build_support::prepare_recompiled_cxx_sources_with_proven_fallthrough_repair(
            &recompiled_dir,
            &out_dir,
        );
    let c_file_count = cxx_sources.len();
    build.files(cxx_sources);
    println!(
        "cargo:warning=fn64-shell: compiling {c_file_count} RecompiledFuncs/*.c files from {} \
         ({jump_snapshot_count} C jump snapshots normalized, {prototype_count} missing C \
         prototypes supplied for C++, and {fallthrough_count} structurally admitted \
         fall-through fragments mended)",
        recompiled_dir.display()
    );
    build.compile("fn64_shell_recompiled");

    // The bridge glue is C++ (recomp_overlays.inl's initializers use
    // `nullptr`), built separately -- same split as oot-boot/build.rs.
    let mut bridge_build = cc::Build::new();
    bridge_build
        .cpp(true)
        .include(bridge_dir.join("include"))
        .include(&recompiled_dir)
        .include(&recomp_h_dir)
        .flag_if_supported("-Wno-everything")
        .warnings(false)
        .file(bridge_dir.join("section_bridge.c"));
    bridge_build.compile("fn64_shell_bridge");

    // The game symbols are now linkable: turn on the boot/window path.
    println!("cargo:rustc-cfg=fn64_game_linked");
    emit_stack_provenance(&recompiled_dir.display().to_string());
    emit_linked_title_manifest(&out_dir, &rom_path, None, false, None);
    println!(
        "cargo:rerun-if-changed={}",
        bridge_dir.join("section_bridge.c").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        bridge_dir.join("include/fn64_mmio_proxy.h").display()
    );
    println!("cargo:rerun-if-changed={}", recompiled_dir.display());
}

fn stage_assisted_lookup(out_dir: &Path) {
    let host_lookup = env::var_os("RECOMP_RS_HOST_LOOKUP").map(PathBuf::from).expect(
            "missing title-specific table: set RECOMP_RS_HOST_LOOKUP for assisted linking or enable cold-host-lookup",
        );
    let host_lookup = host_lookup.canonicalize().unwrap_or_else(|error| {
        panic!(
            "fn64-shell build.rs: RECOMP_RS_HOST_LOOKUP={} cannot be resolved: {error}",
            host_lookup.display()
        )
    });
    if !host_lookup.is_file() {
        panic!(
            "fn64-shell build.rs: RECOMP_RS_HOST_LOOKUP={} is not a file -- expected the \
                 linked title's host_lookup.rs.",
            host_lookup.display()
        );
    }
    println!("cargo:rerun-if-changed={}", host_lookup.display());
    let staged = out_dir.join("host_lookup.rs");
    let table = std::fs::read_to_string(&host_lookup).unwrap_or_else(|error| {
        panic!(
            "fn64-shell build.rs: read host lookup {}: {error}",
            host_lookup.display()
        )
    });
    // Drop the table's leading `//!` inner-doc block. Those are only valid
    // at the top of a file module, and `include!` splices this text into
    // the middle of one -- so they would fail to parse here. Only the
    // contiguous leading block is removed; `//!` cannot legally appear
    // later in the file anyway.
    let body: String = table
        .lines()
        .skip_while(|line| {
            let t = line.trim_start();
            t.starts_with("//!") || t.is_empty()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        body.contains("fn exact_host_lookup"),
        "fn64-shell build.rs: {} does not define exact_host_lookup -- expected a title's \
             rs-lane vram -> adapter table",
        host_lookup.display()
    );
    std::fs::write(&staged, body).unwrap_or_else(|error| {
        panic!(
            "fn64-shell build.rs: stage host lookup into {}: {error}",
            staged.display()
        )
    });
    emit_stack_provenance(&host_lookup.display().to_string());
}

/// Bake the title profile into the binary. This is build identity, just like
/// the linked bodies: a later process-environment change must not relabel an
/// already-built executable.
fn emit_app_title() {
    if let Ok(title) = env::var("FN64_APP_TITLE") {
        assert!(
            !title.trim().is_empty(),
            "fn64-shell build.rs: FN64_APP_TITLE is set but empty"
        );
        assert!(
            !title.contains(['\n', '\r']),
            "fn64-shell build.rs: FN64_APP_TITLE must be a single line"
        );
        println!("cargo:rustc-env=FN64_APP_TITLE={title}");
    }
}

/// Embed the canonical multi-size Windows icon (`RT_ICON` + `RT_GROUP_ICON`)
/// into `fn64.exe` when building for Windows, with zero external crates.
fn emit_windows_app_icon_resource() {
    let manifest_dir = PathBuf::from(
        env::var("CARGO_MANIFEST_DIR").expect("Cargo must provide CARGO_MANIFEST_DIR"),
    );
    let rel_ico = if manifest_dir.join("assets/fn64-app-icon.ico").is_file() {
        "assets/fn64-app-icon.ico"
    } else if manifest_dir.join("../assets/fn64-app-icon.ico").is_file() {
        "../assets/fn64-app-icon.ico"
    } else {
        panic!(
            "fn64-shell build.rs: missing canonical Windows icon asset relative to {}",
            manifest_dir.display()
        );
    };
    println!("cargo:rerun-if-changed={rel_ico}");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
        || env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc")
        || !matches!(
            env::var("CARGO_PKG_NAME").as_deref(),
            Ok("fn64-shell" | "fn64-shell-rs")
        )
    {
        return;
    }

    let ico_path = manifest_dir.join(rel_ico);
    let ico_bytes = std::fs::read(&ico_path).unwrap_or_else(|error| {
        panic!(
            "fn64-shell build.rs: failed to read Windows icon {}: {error}",
            ico_path.display()
        )
    });
    let res_bytes = windows_icon_res::encode_ico_to_res(&ico_bytes).unwrap_or_else(|error| {
        panic!(
            "fn64-shell build.rs: failed to encode {} into Win32 .res: {error}",
            ico_path.display()
        )
    });
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("Cargo must provide OUT_DIR"));
    let res_path = out_dir.join("fn64-app-icon.res");
    std::fs::write(&res_path, res_bytes).unwrap_or_else(|error| {
        panic!(
            "fn64-shell build.rs: failed to write {}: {error}",
            res_path.display()
        )
    });
    println!("cargo:rustc-link-arg-bin=fn64={}", res_path.display());
}

/// Bake the build's game provenance into the binary for `src/stack.rs`'s
/// startup banner: WHERE the linked bodies came from, and WHICH ROM this build
/// validated. Both are build-time facts that no runtime read can recover --
/// `RECOMPILED_DIR` may be unset, changed, or point somewhere else by the time
/// the binary runs, while the bodies compiled into it do not change.
///
/// `option_env!` on the reader side means a content-free build simply has
/// neither, which is the honest answer there.
fn emit_stack_provenance(game_source: &str) {
    println!("cargo:rustc-env=FN64_SHELL_GAME_SOURCE={game_source}");
    if let Ok(rom) = env::var("ROM") {
        println!("cargo:rustc-env=FN64_SHELL_BUILD_ROM={rom}");
    }
}

fn required_env(name: &str, hint: &str) -> PathBuf {
    match env::var(name) {
        Ok(v) => PathBuf::from(v),
        Err(_) => panic!(
            "fn64-shell build.rs: RECOMPILED_DIR was set (linking a game) but required \
             environment variable {name} is not.\n{hint}"
        ),
    }
}

fn emit_unlinked_title_manifest(out_dir: &Path) {
    let body = "\
/// Content-free build: no game is statically linked.
pub static LINKED_TITLE_MANIFEST: Option<fn64_boot_harness::TitleManifest> = None;
";
    std::fs::write(out_dir.join("title_manifest.rs"), body)
        .expect("write unlinked title_manifest.rs");
}

fn verify_canonical_z64(bytes: &[u8]) {
    assert!(
        bytes.len() >= 0x40 && bytes.len().is_multiple_of(4),
        "fn64-shell build.rs: ROM must be at least 64 bytes and 4-byte aligned (got {} bytes)",
        bytes.len()
    );
    let magic = [bytes[0], bytes[1], bytes[2], bytes[3]];
    assert_eq!(
        magic,
        [0x80, 0x37, 0x12, 0x40],
        "fn64-shell build.rs: ROM must be canonical big-endian .z64 (magic 80 37 12 40, got {:02x?})",
        magic
    );
}

fn extract_profile_rom_sha256(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("pub const ROM_SHA256: &str = \"") {
            if let Some(sha) = rest.strip_suffix("\";") {
                if sha.len() == 64 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                    return Some(sha.to_owned());
                }
            }
        }
    }
    None
}

fn emit_linked_title_manifest(
    out_dir: &Path,
    rom_path: &Path,
    video_profile_id: Option<&str>,
    is_rs_lane: bool,
    cold: Option<ColdLookup>,
) {
    let raw_rom = std::fs::read(rom_path).unwrap_or_else(|e| {
        panic!(
            "fn64-shell build.rs: failed to read ROM {} for TitleManifest: {e}",
            rom_path.display()
        )
    });
    println!("cargo:rerun-if-changed={}", rom_path.display());
    verify_canonical_z64(&raw_rom);
    let rom_sha256 = format!("{:x}", Sha256::digest(&raw_rom));

    if let Some(profile_sha) = video_profile_id {
        assert_eq!(
            profile_sha, rom_sha256,
            "fn64-shell build.rs: RECOMP_RS_VIDEO_PROFILE binds ROM {profile_sha}, \
             which does not match build ROM {rom_sha256}"
        );
    }

    // Never derive the compiled title from ROM header bytes (zero ROM content
    // in the built binary). Use FN64_APP_TITLE when explicitly supplied, else
    // a clean SHA-prefixed fallback.
    let title = env::var("FN64_APP_TITLE")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("N64 Game {}", &rom_sha256[..8]));

    let boot_context = env::var_os("FN64_BOOT_CONTEXT").map(|p| {
        let raw_path = PathBuf::from(p);
        let p = raw_path.canonicalize().unwrap_or_else(|e| {
            panic!(
                "fn64-shell build.rs: failed to resolve FN64_BOOT_CONTEXT {}: {e}",
                raw_path.display()
            )
        });
        println!("cargo:rerun-if-changed={}", p.display());
        std::fs::read(&p).unwrap_or_else(|e| {
            panic!(
                "fn64-shell build.rs: failed to read FN64_BOOT_CONTEXT {}: {e}",
                p.display()
            )
        })
    });
    let boot_context_sha256 = boot_context
        .as_ref()
        .map(|bytes| format!("{:x}", Sha256::digest(bytes)));

    let save_chip_expr = match env::var("FN64_SAVE_TYPE")
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .as_deref()
    {
        Some("none" | "no-save" | "nosave") => "fn64_boot_harness::CartridgeSaveChip::None",
        Some("eeprom4k" | "eeprom-4k" | "eep4k") => {
            "fn64_boot_harness::CartridgeSaveChip::Eeprom4k"
        }
        Some("eeprom16k" | "eeprom-16k" | "eep16k") => {
            "fn64_boot_harness::CartridgeSaveChip::Eeprom16k"
        }
        Some("sram" | "sram-banked" | "sram_banked") => {
            "fn64_boot_harness::CartridgeSaveChip::SramBanked"
        }
        Some("flash" | "flashram" | "flash-ram") => {
            "fn64_boot_harness::CartridgeSaveChip::FlashRam"
        }
        Some(other) => panic!(
            "fn64-shell build.rs: invalid FN64_SAVE_TYPE={other:?} \
             (expected none, eeprom4k, eeprom16k, sram, or flash; Controller Pak is SI/PIF, not cartridge save)"
        ),
        None if cold.is_some() => {
            "if crate::host_lookup::DISCOVERED_FLASH_RAM { \
                 fn64_boot_harness::CartridgeSaveChip::FlashRam \
             } else { \
                 fn64_boot_harness::CartridgeSaveChip::SramBanked \
             }"
        }
        None => "fn64_boot_harness::CartridgeSaveChip::SramBanked",
    };

    let tv = env::var("FN64_TV_STANDARD")
        .unwrap_or_else(|_| "ntsc".to_owned())
        .trim()
        .to_ascii_lowercase();
    if let Some(generate) = cold {
        let boot = boot_context
            .as_deref()
            .expect("cold shell: missing boot data (FN64_BOOT_CONTEXT)");
        let source = generate(&raw_rom, &rom_sha256, boot, &tv);
        std::fs::write(out_dir.join("host_lookup.rs"), source).expect("stage cold host lookup");
        emit_stack_provenance(&format!("cold host lookup for ROM {rom_sha256}"));
    }
    let tv_expr = match tv.as_str() {
        "ntsc" => "fn64_boot_harness::TvType::Ntsc",
        "pal" => "fn64_boot_harness::TvType::Pal",
        "mpal" => "fn64_boot_harness::TvType::Mpal",
        other => panic!("fn64-shell build.rs: unknown FN64_TV_STANDARD={other:?}"),
    };

    let cart_handle_expr: String = match env::var("FN64_CART_HANDLE_VRAM").ok() {
        Some(raw) if !raw.trim().is_empty() => {
            let trimmed = raw
                .trim()
                .strip_prefix("0x")
                .or_else(|| raw.trim().strip_prefix("0X"))
                .unwrap_or(raw.trim());
            let addr = u32::from_str_radix(trimmed, 16).unwrap_or_else(|e| {
                panic!("fn64-shell build.rs: invalid FN64_CART_HANDLE_VRAM={raw:?}: {e}")
            });
            format!("Some({addr:#010x})")
        }
        _ => "None".to_owned(),
    };

    let resident_sections_expr: String = match env::var("FN64_RESIDENT_SECTIONS").ok() {
        Some(raw) if !raw.trim().is_empty() => {
            let count = raw.trim().parse::<usize>().unwrap_or_else(|e| {
                panic!("fn64-shell build.rs: invalid FN64_RESIDENT_SECTIONS={raw:?}: {e}")
            });
            format!("Some({count})")
        }
        _ => "None".to_owned(),
    };

    let port_count: u8 = env::var("FN64_PORT_COUNT")
        .ok()
        .map(|raw| {
            let count = raw.trim().parse::<u8>().unwrap_or_else(|e| {
                panic!("fn64-shell build.rs: invalid FN64_PORT_COUNT={raw:?}: {e}")
            });
            assert!(
                (1..=4).contains(&count),
                "fn64-shell build.rs: FN64_PORT_COUNT must be 1..=4 (got {count})"
            );
            count
        })
        .unwrap_or(4);

    let transform_expr = match env::var("FN64_ROM_TRANSFORM")
        .ok()
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some("identity") => "fn64_boot_harness::RomTransform::Identity",
        Some("ineligible") => {
            "fn64_boot_harness::RomTransform::IneligibleForRetailLinker(\
              \"title build declared ineligible for retail ROM linking\")"
        }
        Some(other) => panic!(
            "fn64-shell build.rs: unregistered FN64_ROM_TRANSFORM={other:?} \
             (expected \"identity\" or \"ineligible\")"
        ),
        None if is_rs_lane => "fn64_boot_harness::RomTransform::Identity",
        None => {
            "fn64_boot_harness::RomTransform::IneligibleForRetailLinker(\
              \"C-lane build requires a decompressed build-output ROM; no clean-room retail transform registered\")"
        }
    };

    let bc_expr = match boot_context_sha256 {
        Some(ref sha) => format!("Some({sha:?})"),
        None => "None".to_owned(),
    };
    let profile_expr = match video_profile_id {
        Some(sha) => format!("Some({sha:?})"),
        None => "None".to_owned(),
    };

    let body = format!(
        "static LINKED_ACCEPTED_INPUTS: [fn64_boot_harness::AcceptedRomInput; 1] = [\n\
         \x20   fn64_boot_harness::AcceptedRomInput {{\n\
         \x20       normalized_sha256: {rom_sha256:?},\n\
         \x20       transform: {transform_expr},\n\
         \x20   }},\n\
         ];\n\
         \n\
         pub static LINKED_TITLE_MANIFEST: Option<fn64_boot_harness::TitleManifest> = Some(\n\
         \x20   fn64_boot_harness::TitleManifest {{\n\
         \x20       title: {title:?},\n\
         \x20       normalized_rom_sha256: {rom_sha256:?},\n\
         \x20       boot_context_sha256: {bc_expr},\n\
         \x20       video_profile_id: {profile_expr},\n\
         \x20       save_chip: {save_chip_expr},\n\
         \x20       cart_handle_vram: {cart_handle_expr},\n\
         \x20       resident_sections: {resident_sections_expr},\n\
         \x20       tv_standard: {tv_expr},\n\
         \x20       port_count: {port_count},\n\
         \x20       accepted_inputs: &LINKED_ACCEPTED_INPUTS,\n\
         \x20   }},\n\
         );\n"
    );
    std::fs::write(out_dir.join("title_manifest.rs"), body)
        .expect("write linked title_manifest.rs");
}
