//! fn64-shell (`fn64`): the interactive, windowed harness -- the thing that
//! runs a recompiled N64 game. It uses the headless harness's boot and
//! execution sequence (load ROM, register sections
//! via the C bridge, boot thread 0 on `recomp_entrypoint`, drive
//! `run_one_step`/`advance_virtual_time`), but instead of dumping the VI
//! framebuffer to PNGs it:
//!
//! 1. **Presents** the game's live VI framebuffer (see `framebuffer.rs`) to a
//!    resizable `winit` window every VI swap. The uploaded VI sample extent is
//!    composed into the original N64 4:3 display aspect by default; it does
//!    not become a square-pixel aspect ratio. A live
//!    `osViBlack` request or VI pixel type zero presents opaque black without
//!    reading the framebuffer, matching the renderer scanout path.
//! 2. **Feeds live keyboard input** to the game: the window publishes the
//!    current `PadState` (see `input_map.rs`) as a latest-value pad level,
//!    which every guest step pushes through
//!    `fn64_abi::set_controller_state(0, ..)` so the game's next
//!    `osContGetReadData` sees it.
//! 3. **Wires audio output**: registers `fn64_audio::CpalBackend` via
//!    `fn64_abi::set_audio_backend`, so `osAiSetNextBuffer`'s finished PCM
//!    reaches a live cpal output stream. The linked game/harness separately
//!    registers the recompiled ucode that produces those samples.
//!
//! ## Shell hotkeys
//!
//! Handled before the keyboard reaches the game, so they stay reachable
//! whatever `input.toml` binds:
//!
//! | Key | Effect |
//! |---|---|
//! | F1 | Settings overlay (`overlay.rs`) |
//! | F2 | Screenshot the game frame to a PNG (`screenshot.rs`) |
//! | F3 | Stack + framerate HUD (`stack.rs`); `FN64_HUD=1` starts it open |
//! | F11 | Toggle borderless fullscreen |
//! | Esc | Close the overlay, or exit when it is closed |
//!
//! ## What this build is running on
//!
//! The recompiler lane and the renderer are chosen in two places a player
//! never sees, and both default to the opposite of the intended target stack.
//! `stack.rs` prints a greppable `[fn64-stack]` block naming both -- plus
//! whether a game is linked and which -- unconditionally at startup and again
//! at exit, and F3 puts the same identity on screen with a live framerate.
//! Paste that block into any symptom report; without it the report has no
//! cell.
//!
//! ## Threads
//!
//! Guest boot, the 60 Hz VI-deadline pump and the ABI teardown run on one
//! dedicated `fn64-emu` thread (`emulation_session.rs`), because every
//! `fn64-abi` owner is thread-local. The AppKit/winit main thread owns the
//! window, presenter, overlay and input (`game/window.rs`) and only presents
//! what the emulation thread publishes, so a stalled main thread (live
//! resize, menu tracking, a Space switch) never stalls the guest or its
//! audio. Headless input probes and field captures stay
//! single-threaded and open no event loop.
//!
//! ## Game intake
//!
//! A recompiled game is linked at BUILD time from `RECOMPILED_DIR`/
//! `RECOMP_H_DIR`/`ROM` (see `build.rs`). When those are unset the shell
//! boots raw ROMs and single-game ZIPs at runtime through `fn64-session`:
//! `fn64 --rom <path>`, or a file dropped on the window that opens when no
//! ROM is given (`rom_drop.rs`). `cargo build --workspace` stays green with
//! zero game content either way.
//!
//! Run with a locally recompiled test ROM
//! ```text
//! RECOMPILED_DIR=.../synthetic/RecompiledFuncs \
//! ROM=.../synthetic.z64 \
//! cargo run -p fn64-shell
//! ```

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

// Every module below carrying #[allow(dead_code)] (app_identity,
// device_timing_trace, frame_trip, framebuffer, gamepad, input_map, overlay,
// presentation_trace, pump_census, screenshot, stack, timing, video_config,
// zoom_fill) is consumed by the `#[cfg(fn64_game_linked)]` `game` module (the
// live window loop) and by their own unit tests. In a content-free build (no
// game linked) the binary's `main` never touches them, so `dead_code` would
// fire on every item -- allow it here rather than littering per-item
// attributes; the tests + game module are the real users.
/// Local native compilation of ROMs, and the cache of its results.
#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
mod aot_manager;
#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
mod aot_guard;
#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
mod before_play;
/// The native build of a game the player just closed.
#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
mod finishing;
/// What native compilation to do when; data only.
#[allow(dead_code)]
mod aot_policy;
/// Whether a finished native build may be offered; data only.
#[allow(dead_code)]
mod aot_trial;
/// What the windows of one profile must agree on before compiling, plus
/// profile-scoped UI flags (such as FTUE onboarding completion).
#[allow(dead_code)]
mod profile_state;
#[allow(dead_code)]
mod app_identity;
#[allow(dead_code)]
mod audio_config;
#[allow(dead_code)]
#[cfg(any(fn64_game_linked, fn64_runtime_rom, test))]
mod audio_underrun_seq;
/// Audio/video sync arithmetic: an audio cue's place on the emulated cycle
/// timeline, and the signed millisecond phase between two wall instants.
#[allow(dead_code)]
mod av_sync;
#[cfg(any(fn64_game_linked, fn64_runtime_rom, test))]
mod box_art;
/// fn64's ONE configuration surface: the clap CLI, `fn64.toml`, and the typed
/// `Knobs` struct `main` resolves once and hands downstream. The only place in
/// this crate that reads the process environment.
#[allow(dead_code)]
mod cli;

#[cfg(any(fn64_game_linked, fn64_runtime_rom, test))]
mod controller_replay;
/// Room links are copied and pasted from the home window and the drawer.
#[cfg(any(fn64_game_linked, fn64_runtime_rom, test))]
#[allow(dead_code)]
mod clipboard;
/// The in-game Couch Drawer docked beside the game frame.
#[allow(dead_code)]
mod couch_dock;
/// Content-free UI demo: the real presentation path driven by a synthetic
/// RDRAM field, so a checkout with no game content can still open the window.
#[cfg(not(fn64_game_linked))]
mod demo;
#[allow(dead_code)]
mod device_timing_trace;
#[cfg_attr(not(any(fn64_game_linked, fn64_runtime_rom)), allow(dead_code))]
mod diagnostics_export;
mod display_title;
/// The dedicated `fn64-emu` thread: boot, pacing and ABI teardown off the
/// AppKit main thread, behind an explicit session value.
#[allow(dead_code)]
#[cfg(any(fn64_game_linked, fn64_runtime_rom, test))]
mod emulation_session;
#[allow(dead_code)]
mod flight_recorder;
#[allow(dead_code)]
mod frame_trip;
#[allow(dead_code)]
mod framebuffer;
mod game_identity;
#[cfg(any(fn64_game_linked, fn64_runtime_rom, test))]
mod geometry_playback;
#[allow(dead_code)]
mod hud_anchor;
#[allow(dead_code)]
mod widescreen;
#[cfg(fn64_widescreen_profile)]
include!(concat!(env!("OUT_DIR"), "/video_profile_module.rs"));

#[cfg(fn64_widescreen_profile)]
fn game_profile_lookup(vram: u32) -> Option<fn64_cpu_runtime::RecompFunc> {
    widescreen_profile::lookup(vram).or_else(|| host_lookup::recompiled_or_host_lookup(vram))
}
#[allow(dead_code)]
mod gamepad;
#[allow(dead_code)]
mod input_map;
#[allow(dead_code)]
mod input_presets;
#[cfg_attr(not(any(fn64_game_linked, fn64_runtime_rom)), allow(dead_code))]
mod instant_replay;
/// Operator-facing message text: the content-free build's intake contract and
/// the hotkey hint. Pure string construction, pinned by unit tests.
#[allow(dead_code)]
mod intake;
#[cfg(any(fn64_game_linked, fn64_runtime_rom, test))]
mod isviewer;
/// Stage 8b multi-title library orchestration: the compiled-in `TitlePlugin`
/// registry, the standalone-vs-library launch policy, and the in-process
/// Title A -> Library -> Title B switch proof.
#[cfg_attr(not(any(fn64_game_linked, fn64_runtime_rom)), allow(dead_code))]
mod library;
#[allow(dead_code)]
mod memory_rules;
#[allow(dead_code)]
mod mod_profile;
#[cfg_attr(not(any(fn64_game_linked, fn64_runtime_rom)), allow(dead_code))]
mod netplay;
/// What a player who leaves has read about saves that would be lost.
#[cfg_attr(not(any(fn64_game_linked, fn64_runtime_rom)), allow(dead_code))]
mod leave;
#[cfg(any(fn64_game_linked, fn64_runtime_rom, test))]
mod cartridge_file;
#[cfg(any(fn64_game_linked, fn64_runtime_rom, test))]
mod save_lock;
/// Native code for one ROM, linked in by a generated driver.
#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
mod native_program;
/// Which native games crash at the start or soon after it.
#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
mod native_start;
#[allow(dead_code)]
mod overlay;
#[cfg(any(fn64_game_linked, fn64_runtime_rom, test))]
#[cfg_attr(not(any(fn64_game_linked, fn64_runtime_rom)), allow(dead_code))]
mod perf;
#[allow(dead_code)]
mod play_script;
/// The window presentation surface: one wgpu surface, one texture upload per
/// presented field, one fullscreen blit.
#[allow(dead_code)]
mod present;
/// Two pure present-path decisions: why a frame cannot be cached, and what
/// surface geometry the VI registers imply.
#[allow(dead_code)]
mod present_policy;
#[allow(dead_code)]
mod presentation_trace;
/// Profile directory isolation (`--profile-dir <DIR>`).
#[allow(dead_code)]
mod profile_paths;
/// Per-pump cost attribution, gated by `FN64_PUMP_CENSUS=1`. Answers what is
/// inside a slow pump that is not inside a fast one -- the decomposition the
/// heartbeat's distribution cannot supply.
#[allow(dead_code)]
mod pump_census;
#[cfg(any(fn64_runtime_rom, test))]
mod quick_launch;
#[allow(dead_code)]
mod relaunch;
/// Presentation-only read-only RDRAM memory watchers for Discord Rich Presence
/// and achievements hooks.
#[allow(dead_code)]
mod rich_presence;
/// Curated opt-in Free Open-Source Games catalog fetcher and verifier.
#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
mod homebrew;
/// The no-ROM window of an unlinked build: vets a dropped ROM, then relaunches
/// into it. While in an online room it stays, and runs matches as children.
#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
mod rom_drop;
#[allow(dead_code)]
mod rom_linker;
/// Finding a room's game in the library, and launching it as a child process.
#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
mod room_games;
/// Room state and commands in the Couch UI's terms.
mod room_ui;
/// Cross-platform bounded rolling runtime error and observability log (`#1393`).
#[allow(dead_code)]
mod runtime_log;
/// Built-in online room voice host bridging `fn64-audio::voice` to `RoomClient`.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
mod room_voice;
/// Recent and discovered ROMs for the home view.
#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
mod rom_shelf;
/// Which controller accessories each cartridge uses, plus restart-safe P1
/// accessory selection (`Rumble Pak` / `Controller Pak` / `None`). The ares
/// cartridge table inside stays gated out of linked-game packages.
#[allow(dead_code)]
mod cartridge_accessories;
/// The player's Controller Pak file and the copies kept of it.
#[cfg_attr(not(any(fn64_game_linked, fn64_runtime_rom)), allow(dead_code))]
mod controller_pak;
/// Where a ROM's save file lives: pure path derivation, split from the I/O
/// that opens it.
#[allow(dead_code)]
mod save_file;
#[cfg_attr(not(any(fn64_game_linked, fn64_runtime_rom)), allow(dead_code))]
mod save_preview;
#[cfg_attr(not(any(fn64_game_linked, fn64_runtime_rom)), allow(dead_code))]
mod save_states;
#[allow(dead_code)]
mod screenshot;
/// What this build is running on: the recompiler lane, the renderer, and
/// whether a game is linked. Printed unconditionally at startup and exit.
#[allow(dead_code)]
mod stack;
#[allow(dead_code)]
mod timing;
/// Compiled `TitleManifest`, `TitlePlugin`, and mechanical simulation-setting digest.
#[allow(dead_code)]
mod title;
/// The frame tripwire's settled verdict rendered as an operator line plus a
/// process exit status. Pure; the caller keeps the write and the printing.
#[allow(dead_code)]
mod trip_report;
mod user_profiles;
#[allow(dead_code)]
mod video_config;
#[cfg(windows)]
mod windows_startup;
#[allow(dead_code)]
mod zoom_fill;
#[cfg(test)]
mod zip_fixture;

/// Tests that start child processes hold this shared; a test that drops a file
/// lock and takes it again holds it alone. A child forked in between would
/// inherit the locked descriptor and keep it until its exec.
#[cfg(test)]
static TEST_FORKS: std::sync::RwLock<()> = std::sync::RwLock::new(());

#[cfg(test)]
fn hold_test_forks() -> std::sync::RwLockReadGuard<'static, ()> {
    TEST_FORKS
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn should_check_launch_mode_early(knobs: &cli::Knobs) -> bool {
    knobs.netplay.is_some()
        || ((knobs.patch.is_some()
            || knobs.mod_profile.is_some()
            || knobs.approved_mod_receipt.is_some()
            || knobs.play_script.is_some())
            && !knobs.print_config
            && !knobs.print_build_info)
}

fn launch_knobs() -> Option<cli::Knobs> {
    diagnostics_export::record(diagnostics_export::Event::Startup);
    #[cfg(windows)]
    windows_startup::initialize();
    let knobs = cli::Knobs::from_process();
    if should_check_launch_mode_early(&knobs) {
        if let Err(conflict) = knobs.check_launch_mode() {
            eprintln!("[fn64-shell] {conflict}");
            std::process::exit(2);
        }
    }
    #[cfg(all(feature = "motion-qualification", not(fn64_game_linked)))]
    if let Some(q) = knobs.qualify_motion.as_ref() {
        if knobs.rom.is_some() || knobs.patch.is_some() || knobs.mod_profile.is_some() {
            eprintln!(
                "[fn64-qualify-motion] refusing external ROM, patch, or mod-profile inputs; \
                 Slice 1F qualification accepts built-in synthetic scenes only"
            );
            std::process::exit(2);
        }
        let code = game::motion_qualification::run(&game::motion_qualification::QualifyMotionArgs {
            mode: q.mode.clone(),
            slice: q.slice,
            out_dir: q.out_dir.clone(),
            rates: q.rates.clone(),
            fields: q.fields,
            scale: q.scale,
            samples: q.samples,
            hz: q.hz,
            runs: q.runs,
            ssh_session: q.ssh_session,
        });
        std::process::exit(code);
    }
    #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
    if knobs.debug.record_flight.is_some() {
        return Some(game::recording::isolated(knobs).unwrap_or_else(|err| {
            eprintln!("[fn64-shell] {err}");
            std::process::exit(2)
        }));
    }
    if let Some(output) = &knobs.export_app_identity {
        let export_res = if let Some(rom) = &knobs.rom {
            app_identity::export(rom, output)
        } else if let Some(manifest) = title::LINKED_TITLE_MANIFEST.as_ref() {
            app_identity::export_from_manifest(manifest, output)
        } else {
            eprintln!(
                "[fn64-shell] --export-app-identity requires a ROM on unlinked builds; \
                 supply --rom <path>"
            );
            std::process::exit(2);
        };
        if let Err(error) = export_res {
            eprintln!(
                "[fn64-shell] could not export app identity to {}: {error}",
                output.display()
            );
            std::process::exit(1);
        }
        return None;
    }
    if knobs.print_build_info {
        println!("{}", cli::build_info_json());
        return None;
    }
    if knobs.print_config {
        print!("{}", knobs.to_toml());
        return None;
    }
    if let Err(conflict) = knobs.check_launch_mode() {
        eprintln!("[fn64-shell] {conflict}");
        std::process::exit(2);
    }
    #[cfg(fn64_game_linked)]
    if knobs.memory_rules.is_some() {
        eprintln!(
            "[fn64-shell] --memory-rules is not supported in linked game builds; \
             use an unlinked offline runtime-ROM launch"
        );
        std::process::exit(2);
    }
    #[cfg(fn64_game_linked)]
    if knobs.mod_profile.is_some() {
        eprintln!(
            "[fn64-shell] --mod-profile is not supported in linked game builds; \
             use an unlinked offline runtime-ROM launch"
        );
        std::process::exit(2);
    }
    #[cfg(all(not(fn64_game_linked), not(fn64_runtime_rom)))]
    if knobs.memory_rules.is_some() {
        eprintln!(
            "[fn64-shell] --memory-rules requires the runtime-rom feature; {}",
            intake::contract_notice()
        );
        std::process::exit(2);
    }
    #[cfg(all(not(fn64_game_linked), not(fn64_runtime_rom)))]
    if knobs.mod_profile.is_some() {
        eprintln!(
            "[fn64-shell] --mod-profile requires the runtime-rom feature; {}",
            intake::contract_notice()
        );
        std::process::exit(2);
    }
    #[cfg(any(not(feature = "play-recording"), fn64_game_linked))]
    if knobs.debug.record_flight.is_some() {
        eprintln!(
            "[fn64-shell] --record-flight is not yet wired to capture live controller polls in the interactive shell"
        );
        std::process::exit(2);
    }
    if knobs.debug.replay_flight.is_some() && knobs.debug.export_video.is_none() {
        eprintln!(
            "[fn64-shell] --replay-flight is not yet wired to drive the interactive shell \
             emulation pump (combine with --export-video <PATH.{{mp4,webm}}> for offline video export)"
        );
        std::process::exit(2);
    }
    if let Some(output) = knobs.debug.export_video.as_deref() {
        if let Err(err) = crate::flight_recorder::video::VideoContainer::from_output_path(output) {
            eprintln!("[fn64-shell] {err}");
            std::process::exit(2);
        }
    }
    Some(knobs)
}

/// The engine revision natively compiled games are bound to: the clean commit
/// stamped by release and source-install scripts, or empty for an unstamped
/// local dev build.
#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
pub const ENGINE_REVISION: &[u8] = match option_env!("FN64_AOT_CACHE_REVISION") {
    Some(revision) => revision.as_bytes(),
    None => b"",
};

#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
#[allow(unused_imports)] // For the generated driver; see `play/Cargo.toml`.
pub use fn64_session::GeneratedProgram;

#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
#[allow(unused_imports)] // For the generated driver too.
pub use native_program::NativeCode;

#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
#[allow(unused_imports)]
pub use fn64_runtime::TimingRevision;

/// Entry point of a natively compiled game: this shell, plus `program` for the
/// ROM with SHA-256 `rom_digest`.
#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
#[allow(dead_code)]
pub fn run_native(rom_digest: [u8; 32], code: NativeCode, program: fn() -> GeneratedProgram) {
    native_program::install(rom_digest, code, program);
    run_unlinked();
}

/// Become the native build of `--rom` (or its post-patch effective image when
/// `--patch` or an approved `--mod-profile` is active) if one is cached under
/// `aot-cache/<effective-sha>/`. Every way of starting a game goes through
/// here: the command line, and the relaunches behind the shelf, a dropped ROM
/// and a restart. Returns the launch target if it is to be held back until it
/// has such a build.
#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
fn enter_native_build(knobs: &mut cli::Knobs) -> Option<before_play::HeldLaunch> {
    use aot_manager::{EffectiveRomSource, NotNative, Start};
    use before_play::Next;
    #[cfg(feature = "play-recording")]
    if knobs.debug.record_flight.is_some() {
        return None;
    }
    // Cached unpatched AOT native builds are bypassed when standalone memory
    // rules are supplied so the dynamic-mapped runtime can enforce data-only
    // coherence.
    if knobs.memory_rules.is_some() {
        knobs.no_native = true;
        return None;
    }
    // Online netplay runners must run the exact binary chosen by the room
    // negotiator (cold Static AOT or `--no-native` Dynamic) or caller -- never
    // auto-exec a machine-local cached build (which may include PlayObserved
    // pages) and never hold on the interactive build-first screen.
    if knobs.netplay.is_some() {
        return None;
    }
    if knobs.no_native {
        return None;
    }
    let target = EffectiveRomSource::from_knobs(knobs)?;
    let paths = knobs.profile_paths();
    let (effective_sha, approved_mod_receipt) = match &target {
        EffectiveRomSource::BaseRom(_) => (None, None),
        EffectiveRomSource::SoftPatch { .. } => {
            match aot_manager::effective_rom_identity(&paths, &target) {
                Ok(id) => {
                    if let Some(installed) = native_program::installed() {
                        if installed != id.effective_sha256 {
                            eprintln!(
                                "[fn64-shell] cached native binary is bound to {installed}, \
                                 not soft-patched effective ROM {}; looking up isolated AOT cache",
                                id.effective_sha256
                            );
                        }
                    }
                    (Some(id.effective_sha256), None)
                }
                Err(_) => {
                    // Patch invalid or unreadable: let `Shell::boot` report the
                    // exact error without executing any installed native binary.
                    knobs.no_native = true;
                    return None;
                }
            }
        }
        EffectiveRomSource::ModProfile { .. } => {
            match aot_manager::effective_rom_identity(&paths, &target) {
                Ok(id) => {
                    if let Some(installed) = native_program::installed() {
                        if installed != id.effective_sha256 {
                            eprintln!(
                                "[fn64-shell] cached native binary is bound to {installed}, \
                                 not mod-profile effective ROM {}; looking up isolated AOT cache",
                                id.effective_sha256
                            );
                        }
                    }
                    (Some(id.effective_sha256), id.approved_mod_receipt)
                }
                Err(_) => {
                    // Unapproved receipt, pin mismatch, or manifest error:
                    // never run native code or build-first before approval; let
                    // `Shell::boot` handle confirmation or loud refusal.
                    knobs.no_native = true;
                    return None;
                }
            }
        }
    };
    let start = aot_manager::choose_start_target(
        &paths,
        &target,
        knobs.expected_rom_sha256.as_deref(),
    );
    let installed_mismatches_effective = effective_sha
        .as_deref()
        .is_some_and(|eff| native_program::installed().is_some_and(|inst| inst != eff));
    let (why, dynamic) = match start {
        // An unstamped dev build of fn64 compiles nothing, and says so.
        Start::AsIs
            if aot_manager::engine_revision().is_none()
                && (native_program::installed().is_none() || installed_mismatches_effective) =>
        {
            (NotNative::NoBuild, installed_mismatches_effective)
        }
        Start::AsIs => return None,
        Start::Dynamic(why) => (why, true),
        Start::Become(launch) => {
            println!("[fn64-shell] starting native build {}", launch.game.display());
            if native_program::installed().is_none() {
                if let Ok(current_exe) = std::env::current_exe() {
                    if let Err(error) = relaunch::record_home_shell(&paths, &current_exe) {
                        eprintln!(
                            "[fn64-shell] cannot record parent shell for return-to-home: {error}"
                        );
                    }
                }
            }
            let error = match (&approved_mod_receipt, knobs.approved_mod_receipt.is_none()) {
                (Some(receipt), true) => {
                    relaunch::exec_with_approved_mod_receipt(&launch.game, receipt)
                }
                _ => relaunch::exec(&launch.game, None),
            };
            launch.give_up();
            eprintln!("[fn64-shell] cannot start it ({error}); using the dynamic engine");
            let why = format!("its native version cannot be started ({error})");
            (NotNative::Unknown(why), false)
        }
    };
    let held = match before_play::next(knobs, &why, aot_manager::check_engine(&paths)) {
        Next::Dynamic(note) => {
            knobs.dynamic_note = note;
            None
        }
        // A file that cannot boot, or a game another window plays, is refused
        // by the boot path, as ever.
        Next::BuildFirst => rom_drop::vet_held_launch(knobs, &paths).ok(),
    };
    knobs.no_native |= dynamic && held.is_none();
    held
}

fn log_startup_banner(knobs: &cli::Knobs) {
    let paths = knobs.profile_paths();
    runtime_log::init(&paths);
    runtime_log::install_panic_hook();
    let commit = cli::build_commit()
        .map(|s| &s[..12.min(s.len())])
        .unwrap_or("unknown");
    #[cfg(fn64_game_linked)]
    let mode = "native-linked";
    #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
    let mode = if native_program::installed().is_some() {
        "native"
    } else {
        "portable"
    };
    #[cfg(all(not(fn64_runtime_rom), not(fn64_game_linked)))]
    let mode = "portable";
    runtime_log::info(
        "startup",
        format!(
            "fn64 version={} commit={} target={}/{} mode={} isolated={}",
            env!("CARGO_PKG_VERSION"),
            commit,
            std::env::consts::OS,
            std::env::consts::ARCH,
            mode,
            paths.is_isolated(),
        ),
    );
}

#[cfg(not(fn64_game_linked))]
#[allow(dead_code)] // Natively compiled games enter through `run_native`.
fn main() {
    run_unlinked();
}

#[cfg(not(fn64_game_linked))]
fn run_unlinked() {
    // Unlinked build: no game symbols were linked (RECOMPILED_DIR was unset
    // at build time -- see build.rs). `--demo` drives the real window,
    // framebuffer conversion, and overlay from a synthetic RDRAM field so the
    // UI stack stays verifiable in a checkout with no game content. Otherwise
    // the `runtime-rom` lane boots `--rom`, or opens the drop-a-ROM window.
    //
    // The configuration resolves FIRST, before the banner: `--print-config`
    // and `--help` must answer without a stack line in front of them, and the
    // banner itself now reads the resolved renderer rather than the raw
    // environment.
    #[cfg_attr(not(fn64_runtime_rom), allow(unused_mut))]
    let Some(mut knobs) = launch_knobs() else {
        return;
    };
    log_startup_banner(&knobs);
    if knobs.return_to_home || knobs.home_notice.is_some() {
        knobs.rom = None;
    }
    #[cfg(fn64_runtime_rom)]
    if knobs.finish_native_build {
        return finishing::run(&knobs);
    }
    #[cfg(fn64_runtime_rom)]
    if knobs.trial_start {
        fn64_abi::install_crash_panic_hook();
        return game::try_start(&knobs);
    }
    #[cfg(fn64_runtime_rom)]
    if let (Some(expected), Some(path)) = (&knobs.expected_rom_sha256, &knobs.rom) {
        if let Err(error) = rom_drop::verify_relaunch(path, expected) {
            eprintln!("[fn64-shell] {error}");
            knobs.expected_rom_sha256 = None;
            knobs.rom = None;
            rom_drop::run(&knobs, None, Some(error));
        }
    }
    #[cfg(fn64_runtime_rom)]
    if knobs.standalone {
        let Some(sha) = native_program::installed() else {
            eprintln!("fn64: standalone launch requires a native executable");
            std::process::exit(2);
        };
        let paths = knobs.profile_paths();
        let rom = knobs
            .rom
            .take()
            .unwrap_or_else(|| fn64_rom_intake::cached_rom_path(paths.roms_dir(), &sha));
        if aot_manager::rom_sha256(&rom).as_ref() != Ok(&sha) {
            game::run_linker_or_exit(rom_linker::Target::Native(sha), paths.roms_dir());
        }
        if let Err(error) = paths.create_saves_dir() {
            eprintln!(
                "[fn64-shell] cannot make the saves folder {}: {error}",
                paths.saves_dir().display()
            );
        }
        if let Err(error) = paths.create_states_dir() {
            eprintln!(
                "[fn64-shell] cannot make the states folder {}: {error}",
                paths.states_dir().display()
            );
        }
        knobs.rom = Some(rom);
        knobs.players_game = true;
    }
    #[cfg(fn64_runtime_rom)]
    if let Some(rom) = enter_native_build(&mut knobs) {
        rom_drop::run(&knobs, Some(rom), None);
    }
    // Unconditional, and FIRST: a content-free build is itself a stack fact
    // worth naming, and the demo path opens a window with no game behind it.
    println!("{}", stack::banner(&knobs, None));
    if knobs.field_replay.is_some() {
        eprintln!("[fn64-shell] --field-replay requires a linked game");
        std::process::exit(2);
    }
    #[cfg(not(fn64_runtime_rom))]
    if knobs.play_script.is_some() {
        eprintln!(
            "[fn64-shell] --play-script requires the runtime-rom feature or a linked game; {}",
            intake::contract_notice()
        );
        std::process::exit(2);
    }
    if knobs.controller_replay.is_some() {
        eprintln!(
            "[fn64-shell] --controller-replay requires a linked game; {}",
            intake::contract_notice()
        );
        std::process::exit(2);
    }
    if knobs.netplay.is_some() {
        #[cfg(not(fn64_runtime_rom))]
        {
            eprintln!(
                "[fn64-shell] --netplay-* requires a linked game; {}",
                intake::contract_notice()
            );
            std::process::exit(2);
        }
        #[cfg(fn64_runtime_rom)]
        if knobs.rom.is_none() {
            eprintln!("[fn64-shell] --netplay-* requires --rom <path>");
            std::process::exit(2);
        }
    }
    if knobs.debug.export_video.is_some() {
        eprintln!(
            "[fn64-shell] --export-video requires a linked game; {}",
            intake::contract_notice()
        );
        std::process::exit(2);
    }
    if knobs.demo || (knobs.settings && knobs.rom.is_none()) {
        demo::run(&knobs);
        return;
    }
    #[cfg(fn64_runtime_rom)]
    {
        if knobs.rom.is_some() || knobs.diagnostics.input_probe.is_some() {
            fn64_abi::install_crash_panic_hook();
            game::run(&knobs);
        } else {
            rom_drop::run(&knobs, None, knobs.home_notice.clone());
        }
    }
    #[cfg(not(fn64_runtime_rom))]
    {
        eprintln!("{}", intake::contract_notice());
        std::process::exit(2);
    }
}

#[cfg(fn64_game_linked)]
fn main() {
    // The one resolution of the one configuration surface. Everything below
    // takes the `Knobs` it returns; nothing else in this crate reads the
    // process environment (see cli.rs).
    let Some(knobs) = launch_knobs() else {
        return;
    };
    log_startup_banner(&knobs);
    if knobs.patch.is_some() {
        eprintln!(
            "[fn64-shell] --patch is only supported on the runtime dynamic engine \
             (linked native builds are bound to a fixed unpatched TitleManifest)"
        );
        std::process::exit(2);
    }
    // Before the ROM loads and before any backend is constructed: the two
    // facts that are already fixed (lane, linked game) are printed here so
    // even a run that dies during boot leaves its cell in the log.
    println!("{}", stack::banner(&knobs, None));
    // A guest crash's report then carries the panic location and backtrace.
    fn64_abi::install_crash_panic_hook();
    game::run(&knobs);
}

/// Crate-root alias for the linked emitted crate. The shared per-title
/// `host_lookup.rs` refers to `crate::recompiled` so it does not have to
/// hardcode the shell dependency name `game-recompiled`.
#[cfg(fn64_cpu_runtime)]
pub(crate) use game_recompiled as recompiled;

#[cfg(fn64_cpu_runtime)]
// The standalone build stages either recognized bindings or the assisted table.
mod host_lookup {
    include!(concat!(env!("OUT_DIR"), "/host_lookup.rs"));
}

/// Generated-C bridge entry points for `fn64-shell`.
///
/// The C `extern "C"` declarations exist only when `build.rs` actually compiled
/// `bridge/section_bridge.c` and the generated `RecompiledFuncs` archive
/// (`cfg(all(fn64_game_linked, not(fn64_cpu_runtime)))`). Content-free and
/// `rs`-lane builds omit those externs so Windows MSVC links succeed without a
/// C toolchain, while trapping loudly with the missing symbol names if any
/// bridge entry point is ever reached without a linked C game.
#[cfg_attr(
    not(all(fn64_game_linked, not(fn64_cpu_runtime))),
    allow(dead_code)
)]
mod c_bridge {
    #[cfg(all(fn64_game_linked, not(fn64_cpu_runtime)))]
    #[allow(improper_ctypes)]
    extern "C" {
        fn fn64_bridge_register_all_sections();
        fn fn64_bridge_num_sections() -> usize;
        fn fn64_bridge_register_section_local_funcs();
        fn recomp_entrypoint(rdram: *mut u8, ctx: *mut fn64_abi::RecompContext);
    }

    #[cfg(all(fn64_game_linked, not(fn64_cpu_runtime)))]
    pub(crate) fn register_linked_sections() -> fn64_boot_harness::SectionRegistration {
        // SAFETY: `build.rs` emits `fn64_game_linked` without `fn64_cpu_runtime`
        // only after compiling `bridge/section_bridge.c` into `fn64_shell_bridge`
        // and the generated `RecompiledFuncs` + section-local registration unit
        // into `fn64_shell_recompiled`.
        unsafe {
            fn64_boot_harness::register_linked_sections_with(fn64_boot_harness::LinkedCBridge {
                register_all_sections: fn64_bridge_register_all_sections,
                num_sections: fn64_bridge_num_sections,
                register_section_local_funcs: fn64_bridge_register_section_local_funcs,
            })
        }
    }

    #[cfg(not(all(fn64_game_linked, not(fn64_cpu_runtime))))]
    pub(crate) fn register_linked_sections() -> fn64_boot_harness::SectionRegistration {
        panic!(
            "fn64-shell c_bridge: unlinked C bridge symbols reached without a linked C game \
             (fn64_bridge_register_all_sections, fn64_bridge_num_sections, \
             fn64_bridge_register_section_local_funcs)"
        );
    }

    #[cfg(all(fn64_game_linked, not(fn64_cpu_runtime)))]
    pub(crate) fn c_recomp_entrypoint() -> fn64_abi::RecompFunc {
        recomp_entrypoint
    }

    #[cfg(not(all(fn64_game_linked, not(fn64_cpu_runtime))))]
    pub(crate) fn c_recomp_entrypoint() -> fn64_abi::RecompFunc {
        panic!("fn64-shell c_bridge: unlinked C entrypoint `recomp_entrypoint` reached without a linked C game");
    }

    #[cfg(all(test, not(all(fn64_game_linked, not(fn64_cpu_runtime)))))]
    mod tests {
        #[test]
        fn register_linked_sections_traps_loudly_naming_bridge_symbols() {
            let panic = std::panic::catch_unwind(super::register_linked_sections)
                .expect_err("content-free/non-C register_linked_sections must panic loudly");
            let message = panic
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
                .expect("panic payload must carry diagnostic text");
            assert!(
                message.contains("fn64_bridge_register_all_sections"),
                "expected symbol name in panic message: {message}"
            );
            assert!(
                message.contains("fn64_bridge_num_sections"),
                "expected symbol name in panic message: {message}"
            );
            assert!(
                message.contains("fn64_bridge_register_section_local_funcs"),
                "expected symbol name in panic message: {message}"
            );
        }

        #[test]
        fn c_recomp_entrypoint_traps_loudly_naming_entrypoint_symbol() {
            let panic = std::panic::catch_unwind(super::c_recomp_entrypoint)
                .expect_err("content-free/non-C c_recomp_entrypoint must panic loudly");
            let message = panic
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
                .expect("panic payload must carry diagnostic text");
            assert!(
                message.contains("recomp_entrypoint"),
                "expected symbol name in panic message: {message}"
            );
        }
    }
}

/// Presentation heartbeats, decoupled from when their frames are presented.
/// Pure so that both build lanes test it; only the linked `game` uses it.
#[cfg_attr(not(any(fn64_game_linked, fn64_runtime_rom)), allow(dead_code))]
mod heartbeat {
    /// Guest state sampled when a heartbeat-carrying frame is prepared. The
    /// heartbeat prints when that frame's present is reported, possibly after
    /// later fields ran; it reports this checkpoint, never live state, so its
    /// image, swap, controller read, geometry and audio counters all describe
    /// the same instant.
    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    pub(crate) struct GuestCheckpoint {
        pub swap: u64,
        pub geometry: GeometryCheckpoint,
        pub audio: AudioCheckpoint,
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(crate) struct GeometryCheckpoint {
        pub read: u64,
        pub eligible: u64,
        pub enhanced: u64,
        pub native: u64,
        pub held: u64,
        pub last_native_reason: Option<fn64_render::PresentationGeometryUnavailable>,
        pub stage_scale: u32,
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    pub(crate) struct AudioCheckpoint {
        pub output: fn64_abi::AudioOutputStats,
        pub health: Option<fn64_audio::AudioStreamHealth>,
        pub rates: Option<(u32, u32)>,
        pub ring_frames: Option<u32>,
        pub ai_status: (u64, u64),
        pub ai_length: (u64, u32),
        pub retrace_hz: Option<f64>,
        pub vi_join_skips: u64,
        pub rdp_deadline: (u64, u64),
    }

    /// One presentation heartbeat per 60 guest swaps. Due-ness is decided at
    /// preparation (to sample a checkpoint) and settled at report, against
    /// the checkpoints actually printed.
    #[derive(Debug, Default)]
    pub(crate) struct HeartbeatCadence {
        last_swap: u64,
    }

    impl HeartbeatCadence {
        const SWAPS: u64 = 60;

        pub fn due(&self, swap: u64) -> bool {
            swap >= self.last_swap + Self::SWAPS
        }

        /// The checkpoint a reported frame prints, if it still opens a new
        /// heartbeat window once earlier reports have been settled.
        pub fn take(&mut self, checkpoint: Option<GuestCheckpoint>) -> Option<GuestCheckpoint> {
            let checkpoint = checkpoint.filter(|checkpoint| self.due(checkpoint.swap))?;
            self.last_swap = checkpoint.swap;
            Some(checkpoint)
        }
    }

    /// Submitted/distinct counters are the window's account up to the
    /// reported frame; everything guest-side comes from `geometry`.
    pub(crate) fn geometry_scale_slot(scale: u32) -> usize {
        match scale {
            2 => 0,
            4 => 1,
            8 => 2,
            other => panic!("unexpected presentation geometry scale {other}"),
        }
    }

    pub(crate) fn geometry_heartbeat_line(
        phase: &str,
        geometry: &GeometryCheckpoint,
        submitted: [u64; 3],
        distinct: [u64; 3],
        visible: bool,
        occlusion_epoch: u64,
        stage_hash: Option<&str>,
    ) -> String {
        format!(
            "[fn64-geometry-playback] phase={phase} read={} eligible={} enhanced={} native={} held={} submitted_2x={} submitted_4x={} last_native={:?} visible={} occlusion_epoch={occlusion_epoch} distinct_2x={} distinct_4x={} stage_scale={} stage_sha256={} submitted_8x={} distinct_8x={}",
            geometry.read, geometry.eligible, geometry.enhanced, geometry.native, geometry.held,
            submitted[0], submitted[1], geometry.last_native_reason, u8::from(visible),
            distinct[0], distinct[1], geometry.stage_scale, stage_hash.unwrap_or("unmeasured"),
            submitted[2], distinct[2],
        )
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn checkpoint(swap: u64, read: u64, callbacks: u64) -> GuestCheckpoint {
            GuestCheckpoint {
                swap,
                geometry: GeometryCheckpoint {
                    read,
                    eligible: read,
                    enhanced: read / 2,
                    stage_scale: 2,
                    ..GeometryCheckpoint::default()
                },
                audio: AudioCheckpoint {
                    health: Some(fn64_audio::AudioStreamHealth {
                        callbacks,
                        ..Default::default()
                    }),
                    ..AudioCheckpoint::default()
                },
            }
        }

        /// Forced interleaving: frame A (swap 60, read 10) is prepared and
        /// submitted; frame B (swap 120, read 20) is prepared before A's
        /// report arrives. A's heartbeat must pair A's image with A's own
        /// checkpoint, never the newer live state B was prepared from, and a
        /// frame prepared due before an intervening heartbeat settles must
        /// not print a second heartbeat inside the same 60-swap window.
        #[test]
        fn delayed_reports_pair_each_heartbeat_with_its_own_checkpoint() {
            let mut cadence = HeartbeatCadence::default();
            assert!(cadence.due(60));
            let a = checkpoint(60, 10, 100);
            assert!(cadence.due(120), "B is prepared before A's report settles");
            let b = checkpoint(120, 20, 200);
            let c = checkpoint(130, 21, 210);

            let printed_a = cadence.take(Some(a)).expect("A opens a heartbeat window");
            assert_eq!(printed_a, a);
            let line = geometry_heartbeat_line(
                "heartbeat",
                &printed_a.geometry,
                [1, 0, 2],
                [1, 0, 2],
                true,
                0,
                None,
            );
            assert!(line.contains(" read=10 eligible=10 enhanced=5 "), "{line}");
            assert!(line.contains(" submitted_8x=2 distinct_8x=2"), "{line}");
            assert_eq!(printed_a.audio.health.map(|h| h.callbacks), Some(100));

            assert_eq!(cadence.take(Some(b)), Some(b));
            assert_eq!(cadence.take(Some(c)), None, "within B's window");
            assert_eq!(cadence.take(None), None, "an undue frame never prints");
            assert!(cadence.due(180));
        }

        #[test]
        fn shell_boot_thread_priority_ranks_below_os_priority_idle() {
            assert_eq!(
                crate::SHELL_BOOT_THREAD_PRIORITY,
                fn64_runtime::BOOTSTRAP_THREAD_PRIORITY
            );
            assert!(crate::SHELL_BOOT_THREAD_PRIORITY < fn64_runtime::OS_PRIORITY_IDLE);
        }
    }
}

/// Shared bootstrap priority for both the C and typed-Rust boot lanes.
#[cfg_attr(not(any(fn64_game_linked, test)), allow(dead_code))]
const SHELL_BOOT_THREAD_PRIORITY: fn64_runtime::Priority = fn64_runtime::BOOTSTRAP_THREAD_PRIORITY;

/// Everything that boots and presents a game lives here. The game is either
/// linked (`fn64_game_linked`, set by `build.rs` only when it compiled the
/// RecompiledFuncs) or supplied at runtime (`fn64_runtime_rom`, booted through
/// `fn64-session`). Only the boot lane differs; a linked build wins when both
/// are set. Inner `cfg`s keep the unlinked build from referencing an
/// unresolved `recomp_entrypoint`.
#[cfg(any(fn64_game_linked, fn64_runtime_rom))]
mod game {
    #[cfg(all(feature = "motion-qualification", not(fn64_game_linked)))]
    pub(crate) mod motion_qualification;
    #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
    pub(crate) mod recording;
    #[cfg(fn64_game_linked)]
    mod field_replay;
    mod guest_rdram;
    mod protocol;
    mod restart;
    #[cfg(not(fn64_game_linked))]
    mod trial;
    #[cfg(all(test, not(fn64_game_linked)))]
    mod test_game;
    mod window;
    #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
    pub(crate) use window::ActiveInputDeviceTracker;
    #[cfg(fn64_game_linked)]
    mod frame_capture;
    use crate::emulation_session::{
        merge_pad_and_mouse, quantize_mouse_input, run_paced, sync_pif_ports, AccessoryBridge,
        ControllerPortMask, EmulationEndpoint, FastForwardBlockReason, FastForwardLatch, Flow,
        MouseDeltaLatch, PacedEmulator, PadLatch, RumbleLatch, Schedule, SessionEvent,
        TeardownGuard, TerminalTeardown, Waker,
    };
    use crate::framebuffer::{self, FB_BYTES, FB_HEIGHT, FB_WIDTH};
    use crate::heartbeat::{
        geometry_heartbeat_line, geometry_scale_slot, AudioCheckpoint, GeometryCheckpoint,
        GuestCheckpoint, HeartbeatCadence,
    };
    use crate::input_map::{InputConfig, PadState};
    use crate::netplay::{AdvanceDisposition, NetplayError, NetplaySession, NetplayStatus, SoakStatus};
    use crate::pump_census::CallbackPhase;
    use crate::save_lock::{SaveLock, SaveLockError};
    #[cfg(fn64_game_linked)]
    use crate::timing::{field_ends_at_vi_edge, subfield_device_deadline};
    use crate::timing::{
        vi_field_wall_duration, DrainDecision, RetraceDrain,
        RetraceOutcome, TimingWindow, VideoSyncLandmark, VideoSyncProbe,
    };
    use fn64_runtime::multiplayer::wire::DisconnectReason;
    use guest_rdram::GuestRdram;
    use protocol::{
        EmuCommand, ExitReport, FramePayload, PresentReport, PresentResult, ReadyInfo, Stage,
        UiState,
    };
    use std::sync::Arc;
    use window::{EmuSession, WindowApp};

    #[cfg(fn64_cpu_runtime)]
    use crate::recompiled;

    use winit::event_loop::{ControlFlow, EventLoop};

    // `env_path` lived here: a helper that panicked with "required environment
    // variable <NAME> not set" and named no way to supply it. Both its callers
    // (ROM, FN64_BOOT_CONTEXT) now come off `Knobs`, which resolves a flag, a
    // config file, and the variable, and whose failure message names all
    // three.

    /// Whether the legacy flight recorder may initialize for this session.
    /// Profiled sessions never initialize the legacy flight recorder even when
    /// `--debug-ui` is enabled.
    fn should_init_flight_recorder(knobs: &crate::cli::Knobs, mod_profile_pinned: bool) -> bool {
        !mod_profile_pinned
            && (knobs.debug.ui
                || (!cfg!(feature = "play-recording") && knobs.debug.record_flight.is_some()))
    }

    /// Whether a debug command may trigger flight recording or bundle export.
    fn allows_debug_flight_command(
        mod_profile_pinned: bool,
        cmd: &crate::overlay::DebugCommand,
    ) -> bool {
        !(mod_profile_pinned
            && matches!(
                cmd,
                crate::overlay::DebugCommand::ExportBugReportBundle
                    | crate::overlay::DebugCommand::ToggleFlightRecording
            ))
    }

    /// The right to write this game's save, or `None` if there is no way to lock
    /// it. Ends the process if another window has it. `acquire` gets the path.
    fn lock_save(
        paths: &crate::profile_paths::ProfilePaths,
        knobs: &crate::cli::Knobs,
        rom_sha256: &str,
        acquire: impl FnOnce(&std::path::Path) -> Result<SaveLock, SaveLockError>,
    ) -> Option<SaveLock> {
        let path = crate::save_file::SavePaths::new(paths.saves_dir(), rom_sha256).cartridge;
        let lock = paths
            .has_saves_dir(knobs)
            .map_err(Into::into)
            .and_then(|()| acquire(&path));
        match lock {
            Ok(lock) => Some(lock),
            Err(error @ SaveLockError::InUse) => {
                eprintln!("[fn64-shell] {error}");
                std::process::exit(1);
            }
            Err(error) => {
                eprintln!(
                    "[fn64-shell] WARNING: {}: {error} -- falling back to an IN-MEMORY save \
                     store (progress will NOT persist across exit)",
                    path.display()
                );
                None
            }
        }
    }

    /// The save file that `lock` is for. `None` if it cannot be used.
    fn save_storage_for_rom(
        lock: &SaveLock,
        save_type: fn64_runtime::SaveType,
        confined_root: Option<&std::path::Path>,
    ) -> Option<crate::cartridge_file::CartridgeFile> {
        let path = lock.save();
        let open = || {
            // A linked game declares its device. Validate existing files before mounting.
            #[cfg(fn64_game_linked)]
            {
                let _ = confined_root;
                if path.exists() {
                    fn64_runtime::FileSaveStorage::open_for_device(path, save_type)?;
                }
                crate::cartridge_file::CartridgeFile::open(path, save_type)
            }
            #[cfg(not(fn64_game_linked))]
            match confined_root {
                Some(root) => {
                    crate::cartridge_file::CartridgeFile::open_confined(root, path, save_type)
                }
                None => crate::cartridge_file::CartridgeFile::open(path, save_type),
            }
        };
        match open() {
            Ok(storage) => {
                println!("[fn64-shell] save file ({save_type:?}): {}", path.display());
                Some(storage)
            }
            Err(error) => {
                eprintln!(
                    "[fn64-shell] WARNING: could not open save file {} ({error}) -- falling back \
                     to an IN-MEMORY save store (progress will NOT persist across exit)",
                    path.display()
                );
                None
            }
        }
    }

    struct InFlightFieldPump {
        drain: RetraceDrain,
        start_vi_interrupts: u64,
        /// The budget survives a netplay wait even if the guest stopped VI.
        start_interval: Option<u64>,
        /// The edge [`Shell::pump_edge_then_drain`] has yet to reach before it drains.
        #[cfg(fn64_game_linked)]
        retrace: Option<u64>,
        held_advance: Option<HeldAdvance>,
    }

    /// A time target chosen before a netplay wait. It is reached exactly as
    /// chosen, so a peer that waited and one that did not stop at the same
    /// instants.
    #[derive(Clone, Copy)]
    enum HeldAdvance {
        /// Nothing was runnable; the idle thread gets another turn afterwards.
        Idle(u64),
        HostKernel(u64),
    }

    /// Everything the guest side of a session owns: the booted game, guest
    /// RDRAM, pacing, and every diagnostic sink. Lives on `fn64-emu` (or on
    /// the calling thread for the headless entrypoints); the window side is
    /// [`window::WindowApp`].
    struct Shell {
        #[cfg(fn64_game_linked)]
        replay_identity: Option<(String, fn64_boot_harness::field_replay::TimingStamp)>,
        identity: crate::game_identity::GameIdentity,
        save_chip: fn64_boot_harness::CartridgeSaveChip,
        /// `None` when no slot can belong to this session, as in netplay.
        #[cfg(not(fn64_game_linked))]
        save_states: Option<crate::save_states::SaveStates>,
        #[cfg(not(fn64_game_linked))]
        quick_launch: crate::quick_launch::Launch,
        save_state_board: crate::save_states::SaveStateBoard,
        title_settings: Option<crate::title::TitleSettingsState>,
        #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
        recording: Option<recording::Recording>,
        flight_recorder: Option<crate::flight_recorder::FlightRecorderSession>,
        /// Presentation-only wgpu geometry/texture-pack control handle (present
        /// whenever `WgpuBackend` is active, independent of widescreen support).
        wgpu_control: Option<fn64_render_wgpu::PresentationGeometryControl>,
        vi_standard: fn64_render_wgpu::ViStandard,
        last_interp_swap_count: u64,
        interp_capture_error_logged: bool,
        controller_pak_file: std::rc::Weak<crate::save_file::ControllerPakFile>,
        controller_pak_flush: crate::controller_pak::FlushWatch,
        cartridge_flush: crate::save_file::CartridgeWatch,
        /// Held until the process ends: see [`BootedShell`].
        _save_lock: Option<SaveLock>,
        controller_replay: Option<crate::controller_replay::InstalledReplay>,
        play_script: Option<crate::play_script::PlayScriptSession>,
        play_audio_metrics: Option<Arc<crate::play_script::AudioPlayMetrics>>,
        play_script_field_audio_obs: Vec<fn64_audio::AudioUnderrunObservation>,
        play_script_field_audio_dropped: u64,
        play_last_ai_buffers: u64,
        #[cfg(any(fn64_runtime_rom, fn64_cpu_runtime))]
        play_pre_cpu_receipt: Option<fn64_cpu_runtime::CpuRunReceipt>,
        #[cfg(any(fn64_runtime_rom, fn64_cpu_runtime))]
        play_window_cpu_receipt: Option<fn64_cpu_runtime::CpuRunReceipt>,
        play_end_canonical: u64,
        play_end_batched_idle: u64,
        play_staged_hd_source: Option<StagedHdPinSource>,
        play_staged_native_sig: Option<((u32, u32), u64)>,
        play_staged_resident_sig: Option<(u32, u32, u32, u64)>,
        play_execution_lane: crate::netplay::ExecutionLane,
        netplay: Option<NetplaySession>,
        in_flight_field: Option<InFlightFieldPump>,
        boot_held_advance: Option<u64>,
        netplay_was_stalled: bool,
        /// Silences the held note of a game that waits for another player.
        stall_fade: crate::netplay::StallFade,
        rdram: GuestRdram,
        /// The controller level the window last published.
        pad_latch: PadLatch,
        /// Lock-free relative mouse delta accumulator and routing config.
        mouse_latch: MouseDeltaLatch,
        /// Quantized mouse contribution sampled once per VI field boundary.
        field_mouse_input: (u16, i8, i8),
        /// 4-bit controller port presence mask published by the window thread.
        port_mask: ControllerPortMask,
        /// Maximum controller ports declared by the linked TitleManifest (1..=4).
        port_count: usize,
        /// Last port presence mask applied to `fn64_abi::set_controller_port_state`.
        applied_port_mask: u8,
        /// Last controller state pushed per port to avoid redundant ABI writes.
        last_pushed_pads: [(u16, i8, i8); 4],
        /// 4-bit Rumble Pak motor mask published to the window's gamepad haptics.
        rumble_latch: RumbleLatch,
        /// Shared hold-to-fast-forward eligibility & request latch.
        fast_forward_latch: FastForwardLatch,
        /// Whether fast-forward is currently active on `fn64-emu`.
        fast_forward_active: bool,
        /// Throttles redundant presentations during local offline fast-forward.
        fast_forward_present_gate: crate::timing::FastForwardPresentGate,
        /// Host audio drain/flush toggle synced with local offline fast-forward.
        fast_forward_audio: Option<FastForwardAudioControl>,
        /// True when booted in headless capture/offline-replay mode.
        capture_mode: bool,
        /// Active P1 accessory code and live P1 pak backup restore bridge.
        accessories: AccessoryBridge,
        /// Loaded host audio presentation preferences handed once to the window.
        audio: crate::audio_config::AudioConfig,
        /// Lock-free host audio presentation controls shared with the window/UI.
        audio_controls: Option<fn64_audio::AudioPresentationControls>,
        /// Emulation-thread driver polling any per-title Presentation-only
        /// `AudioPackHook` against read-only guest RDRAM.
        audio_pack_driver: Option<crate::title::AudioPackDriver>,
        /// Emulation-thread driver polling per-title Presentation-only read-only
        /// RDRAM watchers for Discord Rich Presence and achievements.
        rdram_watcher_driver: Option<crate::rich_presence::RdramWatcherDriver>,
        /// Last VI swap count observed by `rdram_watcher_driver`.
        last_watcher_swap_count: u64,
        /// Display settings: the window's copy is authoritative (and edited
        /// live by the Video tab); this one follows it, except `field_camera`,
        /// which this side derives per field.
        video: crate::video_config::VideoConfig,
        /// Window state relevant to presentation decisions.
        ui: UiState,
        /// The window opened and prewarmed; pacing may begin.
        started: bool,
        worker_presentation: bool,
        frame_seq: u64,
        /// The most recent fresh presentation, for OS-driven re-presents.
        last_presented: Option<PreparedRecord>,
        last_swap_count: u64,
        /// Scratch RGBA8888 buffer the VI framebuffer unpacks into before
        /// blitting to the presentation surface -- reused per frame,
        /// reallocated if the framebuffer width changes.
        rgba: Vec<u8>,
        /// Exact successful-submit authority, invalidation generation, and
        /// experiment accounting for pump-driven redraw suppression.
        present_cache: framebuffer::PresentCache,
        /// Experimental exact-input observation/suppression disposition.
        /// Disabled remains the default until a repeated live A/B establishes
        /// both correctness and wall-time effect.
        present_cache_mode: framebuffer::PresentCacheMode,
        /// Current presentation-surface / scratch width in pixels. Starts at
        /// FB_WIDTH and is resized to the game's real VI_WIDTH once a mode is
        /// latched, so the full framebuffer line is presented (not cropped).
        fb_width: usize,
        staged_render_scale: u32,
        staged_scale_fallback: Option<crate::stack::ScaleFallbackReason>,
        geometry_playback: crate::geometry_playback::GeometryPlayback,
        field_history: crate::present::field::FieldHistory,
        geometry_submitted: [u64; 3],
        distinct_geometry_submitted: [u64; 3],
        staged_geometry_field: Option<fn64_render::PresentedPostViField>,
        last_geometry_submission: Option<(u32, fn64_render::PresentedPostViField)>,
        /// Current presentation-surface / scratch height in lines. Starts at
        /// FB_HEIGHT and is resized to the game's own VI active output height
        /// once V_START is latched, so the window shows exactly the
        /// scanned-out rectangle and never rows the game did not render.
        fb_height: usize,
        /// Guest framebuffer sample dimensions (before VI horizontal/vertical
        /// resampling) fed to `AutoScaleController` so Auto display-fit scales
        /// against the real 3D raster size instead of 640-wide post-VI scanout.
        guest_source_size: (u32, u32),
        /// True once `prepare_frame()` has unpacked a VI framebuffer into `rgba`.
        /// Distinct from `reported_first_frame` (a logging latch): a capture
        /// needs to know the buffer holds a real frame, because a freshly
        /// allocated `rgba` is all-zero and would encode as a plausible but
        /// fabricated black PNG.
        rgba_holds_a_frame: bool,
        /// Latest GPU-resident post-VI field staged without CPU readback;
        /// cleared whenever `rgba` becomes the authoritative host buffer.
        last_resident_post_vi: Option<fn64_render::PresentedPostViField>,
        /// Hands out the never-reused frame-dump suffix.
        screenshotter: crate::screenshot::Screenshotter,
        boot_art: Option<std::path::PathBuf>,
        reported_first_frame: bool,
        heartbeat_cadence: HeartbeatCadence,
        /// The newest prepared frame whose fresh presentation was reported.
        last_reported_seq: u64,
        /// The pump ended the run; the window still owes reports for frames
        /// already published.
        drain_reports_on_exit: bool,
        /// Frame-hash tripwire (`FN64_FRAME_TRIP`), `None` when off.
        frame_trip: Option<crate::frame_trip::FrameTrip>,
        /// Settled tripwire verdict, acted on right after the pump that settled it.
        frame_trip_verdict: Option<crate::frame_trip::Verdict>,
        /// Exit code to propagate once the event loop has returned.
        exit_code: Option<i32>,
        /// Recoverable guest fault that stopped the session cleanly without
        /// panicking the host process.
        guest_crash: Option<fn64_abi::GuestCrashReport>,
        /// `--frame-dump <dir>`: write each tripwire frame as a PNG.
        frame_dump_dir: Option<std::path::PathBuf>,
        last_presented_source_generation: Option<fn64_abi::PresentedSourceFieldGeneration>,
        last_presented_post_vi_generation: Option<fn64_abi::PresentedPostViFieldGeneration>,
        /// Emulated-cycle/host-wall epoch, established only after guest code
        /// installs H_SYNC/V_SYNC. Individual VI deadlines are mapped from it
        /// rather than accumulated; lag beyond the catch-up bound moves it.
        emulated_wall_clock: Option<crate::timing::EmulatedWallClock>,
        last_pump_started: Option<std::time::Instant>,
        frame_intervals: TimingWindow,
        /// Pumps in the current heartbeat window whose interval exceeded one
        /// 60 Hz field. Counted rather than derived: the percentile summary
        /// cannot report *how many* frames breached, only where the ranks fell.
        pumps_over_budget: usize,
        pump_times: TimingWindow,
        session_perf: crate::runtime_log::SessionPerfTracker,
        present_times: TimingWindow,
        pump_steps_total: u64,
        pump_steps_max: u64,
        pump_step_samples: u64,
        last_audio_underrun_sample_slots: u64,
        last_audio_contention_sample_slots: u64,
        last_audio_late_callbacks: u64,
        reported_audio_sync_landmark: bool,
        audio_sync_landmark: Option<fn64_audio::AudioSyncLandmark>,
        video_sync_probe: Option<VideoSyncProbe>,
        video_sync_landmark: Option<VideoSyncLandmark>,
        reported_av_sync_pair: bool,
        av_sync_frame_dump_dir: Option<std::path::PathBuf>,
        #[cfg(not(fn64_game_linked))]
        early_play: crate::native_start::EarlyPlay,
        /// Private `observed/` store directory when runtime observed-code
        /// recording is active for this attended solo play session.
        #[cfg(not(fn64_game_linked))]
        observed_store_dir: Option<std::path::PathBuf>,
        /// True once clean exit flushed a changed non-empty `observed/plan.json`.
        #[cfg(not(fn64_game_linked))]
        observed_plan_updated: bool,
        perf: crate::perf::Recorder,
        perf_report: Option<std::path::PathBuf>,
        audio_enabled: bool,
        /// Per-pump phase attribution. Inert unless `FN64_PUMP_CENSUS=1`:
        /// unarmed it is one `bool` load per pump and nothing else.
        pump_census: crate::pump_census::PumpCensus,
        /// The event-loop path that requested irreversible process teardown.
        exit_path: &'static str,
        /// Optional producer-neutral device-event trace, sealed before ABI teardown.
        device_timing_trace: crate::device_timing_trace::DeviceTimingTraceSink,
        /// Optional host-only audio/video correlation trace. Host timestamps
        /// remain separate from deterministic device evidence.
        presentation_trace: crate::presentation_trace::PresentationTraceSink,
        /// Optional census-aligned underrun rows that, unlike the presentation
        /// trace, leave the ordinary presentation path selected.
        audio_underrun_seq: crate::audio_underrun_seq::AudioUnderrunSeq,
        /// Reused destination for the ABI's bounded renderer observation drain.
        render_observation_scratch: Vec<fn64_abi::RenderBatchObservation>,
        render_dp_completion_observation_scratch: Vec<fn64_abi::RenderBatchDpCompletionObservation>,
        render_dp_incomplete_observation_scratch: Vec<fn64_abi::RenderBatchDpIncompleteObservation>,
        guest_task_observation_scratch: Vec<fn64_abi::GuestTaskObservation>,
        vi_scanout_observation_scratch: Vec<fn64_abi::ViScanoutObservation>,
        audio_underrun_observation_scratch: Vec<fn64_audio::AudioUnderrunObservation>,
        audio_buffer_observation_scratch: Vec<fn64_audio::AudioBufferObservation>,
        /// Prevents the pre-exit callback and `run_app` return from sealing twice.
        process_exit_prepared: bool,
        /// The backend `boot()` actually registered, carried so the census
        /// can name it on its first line. A graphics figure without its
        /// renderer beside it is not a result, and reading it back from
        /// `FN64_RENDER` would report the REQUEST rather than the fallback
        /// that may have replaced it.
        active_renderer: &'static str,
        /// Effective profile paths for this session (the isolated child
        /// profile when a mod profile is active, else the outer profile).
        effective_profile_paths: crate::profile_paths::ProfilePaths,
        /// True when launched under a validated M2 mod profile.
        mod_profile_pinned: bool,
        /// The F3 HUD's own rolling timing window. Separate from the
        /// heartbeat's `TimingWindow`s on purpose: `take_stats()` DRAINS
        /// those, so sharing would make the two instruments steal each
        /// other's samples.
        hud_timing: crate::stack::HudTiming,
    }

    /// Lazy readback handle for the currently staged enhanced geometry raster,
    /// retained only during `--play-script` runs so `Stage::Keep` (`FrameChoice::Hold`)
    /// pin fields can hash the exact 4x/HD pixels on screen without per-field readback.
    enum StagedHdPinSource {
        Resident {
            width: u32,
            height: u32,
            image: Arc<dyn fn64_render::ResidentPresentationImage>,
        },
        PreHashed(String),
    }

    impl StagedHdPinSource {
        fn hash(&self) -> Option<String> {
            match self {
                Self::Resident {
                    width,
                    height,
                    image,
                } => image
                    .read_rgba8()
                    .ok()
                    .map(|px| crate::play_script::hash_rgba8(*width, *height, &px)),
                Self::PreHashed(digest) => Some(digest.clone()),
            }
        }
    }

    /// `fn64-emu`'s record of one prepared field: what a successful
    /// presentation of it must attribute, sealed at preparation because only
    /// this thread holds the bytes and the ABI state they came from.
    pub(super) struct PreparedRecord {
        picture_at: Option<std::time::Instant>,
        seq: u64,
        presentation_identity: Option<(
            fn64_abi::PresentedViFieldStage,
            u64,
            fn64_runtime::EmulatedInstant,
        )>,
        swap_count: u64,
        width: usize,
        height: usize,
        blank: bool,
        exact_rgba_hash: Option<u64>,
        dependency: Option<framebuffer::PresentDependency>,
        presented_post_vi: bool,
        staged_render_scale: u32,
        staged_geometry_field: Option<fn64_render::PresentedPostViField>,
        play_picture: Option<crate::play_script::PreparedPlayPicture>,
        requested: u32,
        native_diagnostic: bool,
        /// Sampled only for a heartbeat-carrying frame.
        checkpoint: Option<GuestCheckpoint>,
        policy_before: framebuffer::PresentPolicy,
        present_cache_generation: u64,
        /// The census pump that prepared this frame.
        census_origin: Option<usize>,
    }

    impl AudioCheckpoint {
        fn sample() -> Self {
            Self {
                output: fn64_abi::audio_output_stats(),
                health: fn64_abi::audio_stream_health(),
                rates: fn64_abi::audio_rates(),
                ring_frames: fn64_abi::audio_frames_remaining(),
                ai_status: fn64_abi::ai_status_stats(),
                ai_length: fn64_abi::ai_length_stats(),
                retrace_hz: fn64_abi::retrace_cadence().map(|(_, _, hz)| hz),
                vi_join_skips: fn64_abi::audio_priority_vi_join_skips(),
                rdp_deadline: fn64_abi::rdp_deadline_stall_stats(),
            }
        }
    }

    impl PreparedRecord {
        /// The same staged content re-submitted by an OS redraw: no new
        /// field identity, dependency, or heartbeat.
        fn repeat(&self) -> Self {
            Self {
                picture_at: self.picture_at,
                seq: self.seq,
                presentation_identity: None,
                swap_count: self.swap_count,
                width: self.width,
                height: self.height,
                blank: self.blank,
                exact_rgba_hash: None,
                dependency: None,
                presented_post_vi: false,
                staged_render_scale: self.staged_render_scale,
                staged_geometry_field: self
                    .staged_geometry_field
                    .as_ref()
                    .map(fn64_render::PresentedPostViField::share_native_field),
                play_picture: None,
                requested: self.requested,
                native_diagnostic: self.native_diagnostic,
                checkpoint: None,
                policy_before: self.policy_before,
                present_cache_generation: self.present_cache_generation,
                census_origin: None,
            }
        }

        pub(super) fn carry_play_picture_from(&mut self, older: &Self) {
            if let (Some(newer), Some(older)) =
                (self.play_picture.as_mut(), older.play_picture.as_ref())
            {
                newer.carry_stage_from(older);
            }
        }
    }

    /// How many executor steps to run per window pump before yielding back to
    /// winit, so input/close stay responsive even while the game grinds. One
    /// VI frame is well under this; the cap only bounds a pathological spin.
    const STEPS_PER_PUMP: u64 = 200_000;

    #[cfg(not(fn64_game_linked))]
    struct PreloadedSourceRom {
        ingested: fn64_rom_intake::NormalizedRomImage,
        raw_file_sha256: Option<String>,
        #[cfg(feature = "play-recording")]
        recorded_file: Option<String>,
    }

    #[cfg(not(fn64_game_linked))]
    fn load_source_rom_or_exit(
        knobs: &crate::cli::Knobs,
        rom_path: &std::path::Path,
    ) -> PreloadedSourceRom {
        let mut raw_file_sha256 = None;
        #[cfg(feature = "play-recording")]
        let mut recorded_file = None;
        let ingested = fn64_rom_intake::read_rom_file(rom_path)
            .and_then(|raw| {
                let need_raw_sha = knobs.play_script.is_some()
                    || cfg!(feature = "play-recording") && knobs.debug.record_flight.is_some();
                if need_raw_sha {
                    use sha2::Digest as _;
                    let digest = format!("{:x}", sha2::Sha256::digest(&raw));
                    #[cfg(feature = "play-recording")]
                    if knobs.debug.record_flight.is_some() {
                        recorded_file = Some(digest.clone());
                    }
                    if knobs.play_script.is_some() {
                        raw_file_sha256 = Some(digest);
                    }
                }
                fn64_rom_intake::ingest_rom_payload(raw)
            })
            .unwrap_or_else(|e| {
                if crate::stack::RUNTIME_ROM {
                    crate::runtime_log::warn(
                        "intake",
                        format!("ROM rejected kind={}", crate::runtime_log::intake_error_kind(&e)),
                    );
                    eprintln!("[fn64-shell] cannot load {}: {e}", rom_path.display());
                    std::process::exit(1);
                }
                panic!(
                    "fn64-shell: failed to ingest ROM {}: {e}",
                    rom_path.display()
                )
            });
        if knobs
            .expected_rom_sha256
            .as_ref()
            .is_some_and(|expected| expected != &ingested.sha256)
        {
            eprintln!("[fn64-shell] {}", crate::rom_drop::SOURCE_CHANGED);
            std::process::exit(1);
        }
        PreloadedSourceRom {
            ingested,
            raw_file_sha256,
            #[cfg(feature = "play-recording")]
            recorded_file,
        }
    }

    impl Shell {
        fn boot(
            knobs: &crate::cli::Knobs,
            capture: bool,
            pad_latch: PadLatch,
            port_mask: ControllerPortMask,
            rumble_latch: RumbleLatch,
        ) -> (BootedShell, AbiTeardown) {
            Self::boot_with_session(
                knobs,
                capture,
                pad_latch,
                MouseDeltaLatch::default(),
                port_mask,
                rumble_latch,
                FastForwardLatch::default(),
                AccessoryBridge::default(),
                None,
                #[cfg(not(fn64_game_linked))]
                None,
            )
        }

        fn boot_with_session(
            knobs: &crate::cli::Knobs,
            capture: bool,
            pad_latch: PadLatch,
            mouse_latch: MouseDeltaLatch,
            port_mask: ControllerPortMask,
            rumble_latch: RumbleLatch,
            fast_forward_latch: FastForwardLatch,
            accessories: AccessoryBridge,
            room_view: Option<&fn64_net::room::RoomView>,
            #[cfg(not(fn64_game_linked))] preloaded_rom: Option<PreloadedSourceRom>,
        ) -> (BootedShell, AbiTeardown) {
            let (shell, abi, _) = Self::boot_inner(
                knobs,
                capture,
                pad_latch,
                mouse_latch,
                port_mask,
                rumble_latch,
                fast_forward_latch,
                accessories,
                room_view,
                #[cfg(not(fn64_game_linked))]
                preloaded_rom,
                None,
            )
            .expect("interactive Shell::boot cannot return an offline-video error");
            (shell, abi)
        }

        #[cfg(fn64_game_linked)]
        fn boot_with_offline_flight(
            knobs: &crate::cli::Knobs,
            bundle: &crate::flight_recorder::FlightRecorderBundle,
            audio_backend: crate::flight_recorder::video::OfflineAudioCaptureBackend,
        ) -> Result<
            (
                BootedShell,
                AbiTeardown,
                fn64_abi::AuthoritativeControllerInput,
                crate::flight_recorder::video::FlightReplayInputHandle,
            ),
            crate::flight_recorder::video::OfflineVideoError,
        > {
            let (shell, abi, replay) = Self::boot_inner(
                knobs,
                true,
                PadLatch::default(),
                MouseDeltaLatch::default(),
                ControllerPortMask::default(),
                RumbleLatch::default(),
                FastForwardLatch::default(),
                AccessoryBridge::default(),
                None,
                Some((bundle, audio_backend)),
            )?;
            let (gate, handle) =
                replay.expect("offline flight boot must install replay input source");
            Ok((shell, abi, gate, handle))
        }

        fn boot_inner(
            knobs: &crate::cli::Knobs,
            capture: bool,
            pad_latch: PadLatch,
            mouse_latch: MouseDeltaLatch,
            port_mask: ControllerPortMask,
            rumble_latch: RumbleLatch,
            fast_forward_latch: FastForwardLatch,
            accessories: AccessoryBridge,
            room_view: Option<&fn64_net::room::RoomView>,
            #[cfg(not(fn64_game_linked))] preloaded_rom: Option<PreloadedSourceRom>,
            mut offline_flight: Option<(
                &crate::flight_recorder::FlightRecorderBundle,
                crate::flight_recorder::video::OfflineAudioCaptureBackend,
            )>,
        ) -> Result<
            (
                BootedShell,
                AbiTeardown,
                Option<(
                    fn64_abi::AuthoritativeControllerInput,
                    crate::flight_recorder::video::FlightReplayInputHandle,
                )>,
            ),
            crate::flight_recorder::video::OfflineVideoError,
        > {
            // Before the first pump: `pump_census::enabled()` is consulted
            // from paths with no `Knobs` in scope, so its settings are
            // installed once here rather than threaded through the loop.
            crate::pump_census::install(&knobs.diagnostics.sinks);
            let device_timing_trace =
                crate::device_timing_trace::DeviceTimingTraceSink::from_knobs(
                    &knobs.diagnostics.sinks,
                )
                .unwrap_or_else(|error| panic!("fn64-shell device timing trace: {error}"));
            let presentation_trace = crate::presentation_trace::PresentationTraceSink::from_knobs(
                &knobs.diagnostics.sinks,
            )
            .unwrap_or_else(|error| panic!("fn64-shell presentation trace: {error}"));
            fn64_abi::set_render_batch_observation_enabled(presentation_trace.is_enabled());
            let audio_underrun_seq =
                crate::audio_underrun_seq::AudioUnderrunSeq::from_knobs(&knobs.diagnostics.sinks)
                    .unwrap_or_else(|error| panic!("fn64-shell audio underrun seq: {error}"));
            // Fully resolved in cli.rs: `--rom`, then `fn64.toml`, then
            // `FN64_ROM`, then the historic bare `ROM`.
            let rom_path = knobs.rom.clone().unwrap_or_else(|| {
                panic!(
                    "fn64-shell: no ROM given. Pass --rom <path>, set `rom` in fn64.toml, \
                     or export ROM=<path>."
                )
            });
            println!("[fn64-shell] loading ROM from {}", rom_path.display());
            let play_script_active = knobs.play_script.is_some();
            let mut play_script_raw_file_sha: Option<String> = None;
            #[cfg(fn64_game_linked)]
            let mut replay_file_sha = None;
            #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
            let mut recorded_file = None;
            #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
            let capture = capture || knobs.debug.record_flight.is_some();
            #[cfg(not(fn64_game_linked))]
            let (
                mut resolved_mod_profile,
                mut staged_mod_texture_pack,
                profile_paths,
                ingested,
                patch_provenance,
            ) = if let Some(profile_path) = knobs.mod_profile.as_deref() {
                let outer_paths = knobs.profile_paths();
                let resolved = crate::mod_profile::resolve_mod_profile(
                    &rom_path,
                    profile_path,
                    &outer_paths,
                    knobs.render.backend,
                    Some("fn64-shell"),
                )
                .unwrap_or_else(|error| {
                    crate::runtime_log::warn(
                        "intake",
                        format!(
                            "ROM rejected (mod_profile) kind={}",
                            crate::runtime_log::mod_profile_error_kind(&error)
                        ),
                    );
                    eprintln!(
                        "[fn64-shell] mod profile {} rejected: {error}",
                        profile_path.display()
                    );
                    std::process::exit(2);
                });

                let actual_hex = resolved.receipt_sha256.to_hex();
                if let Some(pinned) = knobs.approved_mod_receipt.as_deref() {
                    if pinned != actual_hex {
                        eprintln!(
                            "[fn64-shell] {}",
                            crate::mod_profile::ModProfileError::ApprovedReceiptPinMismatch {
                                pinned: pinned.to_owned(),
                                actual: actual_hex,
                            }
                        );
                        std::process::exit(2);
                    }
                }
                let already_approved = crate::mod_profile::check_receipt_approved(
                    &outer_paths,
                    resolved.receipt_sha256,
                    &resolved.canonical_receipt_bytes,
                )
                .unwrap_or_else(|error| {
                    eprintln!("[fn64-shell] {error}");
                    std::process::exit(2);
                });

                println!("{}", resolved.preview.format_cli_summary());
                if !already_approved {
                    if knobs.approved_mod_receipt.is_some() {
                        eprintln!(
                            "[fn64-shell] {}",
                            crate::mod_profile::ModProfileError::ApprovalRequired {
                                receipt: actual_hex,
                            }
                        );
                        std::process::exit(2);
                    }
                    use std::io::{IsTerminal as _, Write as _};
                    if knobs.is_attended() && std::io::stdin().is_terminal() {
                        eprint!(
                            "[fn64-shell] Approve receipt {actual_hex} and launch mod profile? [y/N]: "
                        );
                        let _ = std::io::stderr().flush();
                        let mut answer = String::new();
                        if std::io::stdin().read_line(&mut answer).is_err() {
                            eprintln!("[fn64-shell] mod profile launch aborted: could not read confirmation");
                            std::process::exit(2);
                        }
                        let trimmed = answer.trim();
                        if !trimmed.eq_ignore_ascii_case("y") && !trimmed.eq_ignore_ascii_case("yes") {
                            eprintln!("[fn64-shell] mod profile launch declined by user");
                            std::process::exit(2);
                        }
                        crate::mod_profile::record_receipt_approval(
                            &outer_paths,
                            resolved.receipt_sha256,
                            &resolved.canonical_receipt_bytes,
                        )
                        .unwrap_or_else(|error| {
                            eprintln!("[fn64-shell] could not store mod profile approval: {error}");
                            std::process::exit(1);
                        });
                    } else {
                        eprintln!(
                            "[fn64-shell] {}",
                            crate::mod_profile::ModProfileError::ApprovalRequired {
                                receipt: actual_hex,
                            }
                        );
                        std::process::exit(2);
                    }
                }

                let staged_pack = crate::mod_profile::materialize_approved_child_profile(
                    &resolved,
                    &outer_paths,
                )
                .unwrap_or_else(|error| {
                    eprintln!("[fn64-shell] could not materialize mod profile: {error}");
                    std::process::exit(1);
                });
                if let Err(error) = crate::netplay::set_mod_profile_session_active(true) {
                    eprintln!("[fn64-shell] {error}");
                    std::process::exit(2);
                }
                let child_paths = resolved.child_profile_paths.clone();
                let derived = resolved.derived_image.clone();
                (Some(resolved), staged_pack, child_paths, derived, None)
            } else {
                let preloaded =
                    preloaded_rom.unwrap_or_else(|| load_source_rom_or_exit(knobs, &rom_path));
                play_script_raw_file_sha = preloaded.raw_file_sha256;
                #[cfg(feature = "play-recording")]
                {
                    recorded_file = preloaded.recorded_file;
                }
                let source_ingested = preloaded.ingested;
                let (ingested, patch_provenance) = if let Some(patch_path) = &knobs.patch {
                    let patched = fn64_rom_intake::read_patch_file(patch_path)
                        .and_then(|patch_bytes| {
                            if matches!(
                                fn64_rom_intake::detect_patch_format(&patch_bytes),
                                Ok(fn64_rom_intake::PatchFormat::Vcdiff)
                            ) {
                                return Err(fn64_rom_intake::PatchError::VcdiffRequiresProfile);
                            }
                            fn64_rom_intake::apply_soft_patch_to_image(
                                &source_ingested,
                                &patch_bytes,
                            )
                        })
                        .unwrap_or_else(|e| {
                            if crate::stack::RUNTIME_ROM {
                                crate::runtime_log::warn(
                                    "intake",
                                    format!(
                                        "ROM rejected (soft_patch) kind={}",
                                        crate::runtime_log::patch_error_kind(&e)
                                    ),
                                );
                                eprintln!(
                                    "[fn64-shell] cannot apply soft-patch {} to {}: {e}",
                                    patch_path.display(),
                                    rom_path.display()
                                );
                                std::process::exit(1);
                            }
                            panic!(
                                "fn64-shell: failed to apply soft-patch {} to {}: {e}",
                                patch_path.display(),
                                rom_path.display()
                            )
                        });
                    let preview = crate::rom_drop::PatchedLaunchPreview::from_patched(
                        &rom_path,
                        patch_path,
                        &patched,
                        &knobs.profile_paths(),
                    );
                    println!("[fn64-shell] {}", preview.summary_line());
                    (patched.image, Some(patched.provenance))
                } else {
                    (source_ingested, None)
                };
                (None, None, knobs.profile_paths(), ingested, patch_provenance)
            };
            #[cfg(fn64_game_linked)]
            let (profile_paths, ingested, _patch_provenance) = {
                let source_ingested = fn64_rom_intake::read_rom_file(&rom_path)
                    .and_then(|raw| {
                        if knobs.field_replay.is_some() || play_script_active {
                            use sha2::Digest as _;
                            let digest = format!("{:x}", sha2::Sha256::digest(&raw));
                            if knobs.field_replay.is_some() {
                                replay_file_sha = Some(digest.clone());
                            }
                            if play_script_active {
                                play_script_raw_file_sha = Some(digest);
                            }
                        }
                        fn64_rom_intake::ingest_rom_payload(raw)
                    })
                    .unwrap_or_else(|e| {
                        panic!(
                            "fn64-shell: failed to ingest ROM {}: {e}",
                            rom_path.display()
                        )
                    });
                let (ingested, patch_provenance) = if let Some(patch_path) = &knobs.patch {
                    let patched = fn64_rom_intake::read_patch_file(patch_path)
                        .and_then(|patch_bytes| {
                            if matches!(
                                fn64_rom_intake::detect_patch_format(&patch_bytes),
                                Ok(fn64_rom_intake::PatchFormat::Vcdiff)
                            ) {
                                return Err(fn64_rom_intake::PatchError::VcdiffRequiresProfile);
                            }
                            fn64_rom_intake::apply_soft_patch_to_image(
                                &source_ingested,
                                &patch_bytes,
                            )
                        })
                        .unwrap_or_else(|e| {
                            panic!(
                                "fn64-shell: failed to apply soft-patch {} to {}: {e}",
                                patch_path.display(),
                                rom_path.display()
                            )
                        });
                    println!("[fn64-shell] {}", patched.provenance.identity_preview());
                    (patched.image, Some(patched.provenance))
                } else {
                    (source_ingested, None)
                };
                (knobs.profile_paths(), ingested, patch_provenance)
            };
            #[cfg(not(fn64_game_linked))]
            let mod_profile_pinned = resolved_mod_profile.is_some();
            #[cfg(fn64_game_linked)]
            let mod_profile_pinned = false;
            #[cfg(not(fn64_game_linked))]
            let mod_profile_native_aot_eligible = resolved_mod_profile
                .as_ref()
                .is_none_or(|p| p.native_aot_ineligible_reason().is_none());
            #[cfg(not(fn64_game_linked))]
            let mod_profile_sim_policy = resolved_mod_profile
                .as_ref()
                .map(|p| *p.sim_policy_sha256.as_bytes());
            #[cfg(fn64_game_linked)]
            let mod_profile_sim_policy: Option<[u8; 32]> = None;
            #[cfg(not(fn64_game_linked))]
            let mod_profile_receipt_digest = resolved_mod_profile
                .as_ref()
                .map(|p| *p.receipt_sha256.as_bytes());
            let rom_bytes = ingested.bytes;
            println!(
                "[fn64-shell] ROM size: {} bytes (source order: {})",
                rom_bytes.len(),
                ingested.source_order
            );
            let identity = crate::game_identity::GameIdentity::for_launch(
                &rom_bytes,
                crate::game_identity::build_time_app_title().as_deref(),
                knobs,
                &profile_paths,
            )
            .unwrap_or_else(|e| {
                panic!(
                    "fn64-shell: invalid game identity for {}: {e}",
                    rom_path.display()
                )
            });
            #[cfg(not(fn64_game_linked))]
            let mut raw_title_settings = if let Some(resolved) = resolved_mod_profile.as_ref() {
                resolved.title_settings_toml_map()
            } else {
                knobs
                    .game_settings(identity.id())
                    .cloned()
                    .unwrap_or_default()
            };
            #[cfg(fn64_game_linked)]
            let mut raw_title_settings = knobs
                .game_settings(identity.id())
                .cloned()
                .unwrap_or_default();
            #[cfg(fn64_game_linked)]
            let manifest = crate::title::LINKED_TITLE_MANIFEST.as_ref();
            #[cfg(not(fn64_game_linked))]
            let (prepared_rom, manifest) = if let Some(resolved) = resolved_mod_profile.as_mut() {
                let prepared = resolved.take_prepared_rom().unwrap_or_else(|error| {
                    eprintln!("[fn64-shell] mod profile boot setup failed: {error}");
                    std::process::exit(1);
                });
                let resolved_save_chip = resolved.save_chip;
                println!(
                    "[fn64-shell] save chip: {resolved_save_chip:?} (mod-profile derived discovery)"
                );
                let manifest = crate::title::runtime_title_manifest(
                    &identity,
                    resolved.tv_type,
                    resolved_save_chip,
                );
                (prepared, Some(manifest))
            } else {
                #[cfg(test)]
                let discover = test_game::discover;
                #[cfg(not(test))]
                let discover = fn64_session::PreparedRom::discover;
                #[cfg(all(test, feature = "play-recording"))]
                let discover = |rom: &[u8], options| {
                    if recording::SYNTHETIC.get() {
                        Ok(fn64_session::PreparedRom::from_boot_bank_for_test(
                            rom.to_vec(), 0x1000, 0x101000, 0x8000_0400, options,
                        ))
                    } else if recorded_file.is_some() {
                        // `recording::desktop_trial` plays a real cartridge.
                        fn64_session::PreparedRom::discover(rom, options)
                    } else {
                        discover(rom, options)
                    }
                };
                let prepared = discover(
                    &rom_bytes,
                    fn64_session::DiscoverOptions {
                        log_tag: Some("fn64-shell"),
                        ..Default::default()
                    },
                )
                .unwrap_or_else(|error| {
                    crate::runtime_log::warn(
                        "intake",
                        format!(
                            "ROM rejected (discover) kind={}",
                            crate::runtime_log::session_error_kind(&error)
                        ),
                    );
                    eprintln!("[fn64-shell] cannot boot {}: {error}", rom_path.display());
                    std::process::exit(1)
                });
                let prepared = match patch_provenance {
                    Some(provenance) => prepared.with_patch_provenance(provenance),
                    None => prepared,
                };
                let explicit_save_chip = crate::title::take_save_type(&mut raw_title_settings);
                let save_inference = prepared.save_inference();
                let resolved_save_chip = explicit_save_chip
                    .unwrap_or_else(|| crate::title::inferred_save_chip(&prepared));
                match explicit_save_chip {
                    Some(chip) => println!(
                        "[fn64-shell] save chip: {chip:?} (explicit override; inferred {:?} via {:?})",
                        save_inference.chip, save_inference.provenance
                    ),
                    None => println!(
                        "[fn64-shell] save chip: {resolved_save_chip:?} (inferred via {:?})",
                        save_inference.provenance
                    ),
                }
                let manifest = crate::title::runtime_title_manifest(
                    &identity,
                    prepared.tv_type(),
                    resolved_save_chip,
                );
                (prepared, Some(manifest))
            };
            if let Some(manifest) = manifest {
                manifest
                    .validate_runtime_boot(identity.id(), None, None, None)
                    .unwrap_or_else(|err| {
                        panic!("fn64-shell: compiled title manifest rejected boot: {err}")
                    });
            }
            let session_video =
                knobs.session_video_overrides_for_game(identity.id(), profile_paths.config_dir());
            let mut video = crate::video_config::VideoConfig::load_in(
                profile_paths.config_dir(),
                session_video.overscan,
            );
            video.rom_sha = Some(identity.id().to_owned());
            #[cfg(fn64_game_linked)]
            let initial_dynamic_fallback = false;
            #[cfg(not(fn64_game_linked))]
            let initial_dynamic_fallback = knobs.no_native
                || knobs.bypasses_native_aot()
                || !crate::native_program::covers(identity.id());
            crate::apply_launch_video_overrides(
                &mut video,
                &session_video,
                capture,
                knobs.is_interactive_desktop_play(),
                knobs.room_link.is_some(),
                initial_dynamic_fallback,
            );
            #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
            if recorded_file.is_some() {
                video.resolution_override = Some(crate::video_config::RenderResolution::Quadruple);
            }
            crate::widescreen::initialize(identity.id());
            let flash_handle_setting = raw_title_settings
                .get("flash-handle-vram")
                .and_then(toml::Value::as_integer);
            let flash_handle = crate::title::FlashHandleVram::take_from(&mut raw_title_settings);
            let explicit_p1_accessory =
                crate::cartridge_accessories::take_p1_accessory(&mut raw_title_settings);
            let plugin = manifest
                .map(crate::title::LinkedTitlePlugin::new)
                .expect("fn64-shell: linked build must declare a title manifest");
            // A choice saved for this game replaces the default, either way.
            #[cfg(not(fn64_game_linked))]
            let plugin = if mod_profile_pinned {
                let chip = manifest.map_or(
                    fn64_boot_harness::CartridgeSaveChip::SramBanked,
                    |m| m.save_chip,
                );
                if crate::mod_profile::mod_profile_controller_pak_default(chip) {
                    plugin.with_controller_pak_by_default()
                } else {
                    plugin
                }
            } else if !capture
                && explicit_p1_accessory.is_none()
                && crate::cartridge_accessories::starts_with_controller_pak(
                    knobs,
                    &raw_title_settings,
                    &rom_bytes,
                ) {
                plugin.with_controller_pak_by_default()
            } else {
                plugin
            };
            #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
            let plugin = if recorded_file.is_some()
                && knobs.debug.record_controller_pak
                    .unwrap_or_else(|| recording::controller_pak(&rom_bytes))
            {
                plugin.with_controller_pak_by_default()
            } else {
                plugin
            };
            #[cfg(not(fn64_game_linked))]
            let mut title_settings = if mod_profile_pinned {
                crate::title::TitleSettingsState::new_strict(
                    Box::new(plugin),
                    Some(&raw_title_settings),
                    identity.id().to_owned(),
                )
            } else {
                crate::title::TitleSettingsState::new(
                    Box::new(plugin),
                    Some(&raw_title_settings),
                    identity.id().to_owned(),
                )
            };
            #[cfg(fn64_game_linked)]
            let mut title_settings = crate::title::TitleSettingsState::new(
                Box::new(plugin),
                Some(&raw_title_settings),
                identity.id().to_owned(),
            );
            let enable_controller_pak = title_settings.effective("controller-pak")
                == Some(fn64_ui::SettingValue::Bool(true))
                && knobs.netplay.is_none_or(|config| {
                    config
                        .ports()
                        .contains(fn64_runtime::ControllerPort::PORT_1)
                });
            let active_p1_accessory = crate::cartridge_accessories::resolve_p1_accessory(
                explicit_p1_accessory,
                enable_controller_pak,
            );
            if let Some(id) = crate::widescreen::profile_id() {
                let setting_camera = title_settings.effective("camera").and_then(|v| match v {
                    fn64_ui::SettingValue::Enum(s) => {
                        crate::video_config::CameraAspect::from_setting_variant(&s)
                    }
                    _ => None,
                });
                let camera = session_video
                    .camera
                    .or_else(|| video.game_cameras.get(id).copied())
                    .or(setting_camera)
                    .unwrap_or_default();
                if title_settings.effective("camera").is_some() {
                    title_settings.set_and_apply(
                        "camera",
                        fn64_ui::SettingValue::Enum(camera.setting_variant().to_owned()),
                        &mut video,
                        false,
                    );
                } else {
                    crate::widescreen::request(camera);
                }
                println!(
                    "[fn64-shell] linked camera profile: {camera:?} ({})",
                    identity.display_title()
                );
            } else if matches!(
                session_video.camera,
                Some(
                    crate::video_config::CameraAspect::Widescreen
                        | crate::video_config::CameraAspect::Ultrawide
                )
            ) {
                panic!(
                    "fn64-shell: this linked game has no widescreen camera profile for ROM {}",
                    identity.id()
                );
            }
            title_settings.apply_all();
            if mod_profile_pinned {
                #[cfg(not(fn64_game_linked))]
                if let Some(resolved) = resolved_mod_profile.as_ref() {
                    if title_settings.simulation_digest() != resolved.active_title_simulation_digest
                    {
                        eprintln!(
                            "[fn64-shell] mod-profile booted title simulation settings digest \
                             diverged from verified receipt S; aborting launch"
                        );
                        std::process::exit(2);
                    }
                }
                title_settings.freeze();
            }
            let digest = title_settings.simulation_digest();
            let digest_hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
            println!("[fn64-shell] simulation settings digest: {digest_hex}");
            #[cfg(fn64_cold_host_lookup)]
            let discovered_flash_handle_vram = crate::host_lookup::DISCOVERED_FLASH_HANDLE_VRAM;
            #[cfg(not(fn64_cold_host_lookup))]
            let discovered_flash_handle_vram: Option<u32> = None;
            let tv_type = manifest.map_or(fn64_boot_harness::TvType::Ntsc, |m| m.tv_standard);
            let save_chip = manifest.map_or(
                fn64_boot_harness::CartridgeSaveChip::SramBanked,
                |m| m.save_chip,
            );
            let discovered_flash_handle_vram_for_save =
                (save_chip == fn64_boot_harness::CartridgeSaveChip::FlashRam)
                    .then_some(discovered_flash_handle_vram)
                    .flatten();
            let effective_flash_handle_policy: i64 = flash_handle_setting
                .or_else(|| discovered_flash_handle_vram_for_save.map(i64::from))
                .unwrap_or_default();
            let mut netplay_boot_policy = Vec::new();
            if knobs.netplay.is_some() || knobs.field_replay.is_some() {
                netplay_boot_policy.extend(
                    knobs
                        .boot
                        .effective_cart_handle_vram(manifest)
                        .to_le_bytes(),
                );
                netplay_boot_policy.extend(
                    (knobs.boot.effective_resident_sections(manifest) as u64).to_le_bytes(),
                );
                netplay_boot_policy.extend(effective_flash_handle_policy.to_le_bytes());
            }
            #[cfg(fn64_game_linked)]
            let mut rdram = {
                let mut rdram = fn64_boot_harness::new_rdram(tv_type, &rom_bytes);
                fn64_boot_harness::seed_ipl3_image(&mut rdram, &rom_bytes);
                fn64_abi::load_rom(rom_bytes.clone());
                rdram
            };
            #[cfg(not(fn64_game_linked))]
            let installed_rom = {
                let installed = prepared_rom.install();
                fn64_session::configure_interactive_observation();
                fn64_abi::set_device_trace_enabled(device_timing_trace.is_enabled());
                installed
            };
            #[cfg(fn64_game_linked)]
            let rdram_len = rdram.len();
            #[cfg(not(fn64_game_linked))]
            let rdram_len = fn64_session::GUEST_RDRAM_LEN;
            if let Some(handle) = flash_handle {
                handle.register(save_chip);
            } else if let Some(vram) = discovered_flash_handle_vram_for_save {
                fn64_abi::set_flash_handle_vram(vram);
            } else {
                #[cfg(not(fn64_game_linked))]
                if save_chip == fn64_boot_harness::CartridgeSaveChip::FlashRam {
                    installed_rom.bind_flash_handle();
                }
            }

            // The game's aligned __CartRomHandle BSS address: declared manifest
            // (trapping on conflicting explicit override) > explicit override > default.
            #[cfg(fn64_game_linked)]
            fn64_abi::set_cart_rom_handle_vram(knobs.boot.effective_cart_handle_vram(manifest));

            // Save-backing store sized and typed from the compiled TitleManifest
            // (SHA-keyed under `<profile_dir>/saves/<sha256>.sav` with one-time
            // 32 KiB SRAM migration from `<stem>.sav`). For offline flight
            // export, save installation happens right after manifest validation
            // below so a `SaveTypeMismatch` surfaces before `BootSaveLengthMismatch`.
            let isolated_storage = capture || play_script_active;
            if !mod_profile_pinned {
                if let Err(error) = profile_paths
                    .ensure_game_dirs(knobs, isolated_storage || offline_flight.is_some())
                {
                    eprintln!(
                        "[fn64-shell] cannot make profile save/state folders under {}: {error}",
                        profile_paths.saves_dir().display()
                    );
                }
            }
            let mut cartridge_flush = crate::save_file::CartridgeWatch::default();
            let mut mounted_cartridge = None;
            let mut volatile_save = None;
            let mut save_lock = None;
            if offline_flight.is_none() {
                match save_chip.save_type() {
                    None => {
                        if !isolated_storage {
                            let existing_save = crate::save_file::save_path_for_sha(
                                profile_paths.saves_dir(),
                                identity.id(),
                            );
                            if let Ok(meta) = std::fs::metadata(&existing_save) {
                                eprintln!(
                                    "[fn64-shell] NOTE: preserving existing save file {} ({} bytes) \
                                     untouched; cartridge save chip is None (set `save-type` in \
                                     fn64.toml to override)",
                                    existing_save.display(),
                                    meta.len()
                                );
                            }
                        }
                        crate::title::install_save_for_chip(save_chip, None);
                    }
                    Some(save_type) if isolated_storage => {
                        crate::title::install_save_for_chip(
                            save_chip,
                            Some(Box::new(fn64_runtime::InMemorySaveStorage::for_device(
                                save_type,
                            ))),
                        );
                    }
                    Some(save_type) => {
                        #[cfg(not(fn64_game_linked))]
                        let confined_save_root = resolved_mod_profile
                            .as_ref()
                            .map(|p| p.child_profile_root.clone());
                        #[cfg(fn64_game_linked)]
                        let confined_save_root: Option<std::path::PathBuf> = None;
                        #[cfg(not(fn64_game_linked))]
                        let acquire = |path: &std::path::Path| match confined_save_root.as_deref() {
                            Some(root) => SaveLock::acquire_confined(root, path),
                            None => SaveLock::acquire(path),
                        };
                        #[cfg(fn64_game_linked)]
                        let acquire = |_: &std::path::Path| {
                            let saves_dir = profile_paths.saves_dir();
                            SaveLock::acquire_and_migrate(
                                saves_dir,
                                identity.id(),
                                &rom_path,
                                save_chip,
                            )
                        };
                        save_lock = lock_save(&profile_paths, knobs, identity.id(), acquire);
                        let file = save_lock.as_ref().and_then(|lock| {
                            save_storage_for_rom(lock, save_type, confined_save_root.as_deref())
                        });
                        use crate::cartridge_file::MountedCartridge;
                        let storage = match file {
                            Some(file) => {
                                cartridge_flush.has_file(file.behind());
                                MountedCartridge::file(file)
                            }
                            None => {
                                if mod_profile_pinned || knobs.netplay.is_some() {
                                    eprintln!(
                                        "[fn64-shell] required save storage unavailable for {}; aborting launch",
                                        identity.id()
                                    );
                                    std::process::exit(1);
                                }
                                let (save, used) = crate::save_file::VolatileSave::new(save_type);
                                volatile_save = Some(used.clone());
                                let path = crate::save_file::save_path_for_sha(
                                    profile_paths.saves_dir(),
                                    identity.id(),
                                );
                                MountedCartridge::volatile(save, used, path)
                            }
                        };
                        mounted_cartridge = Some(storage.clone());
                        crate::title::install_save_for_chip(save_chip, Some(Box::new(storage)));
                    }
                }
            }

            #[cfg(all(fn64_game_linked, not(fn64_cpu_runtime)))]
            {
                let registration = crate::c_bridge::register_linked_sections();
                println!(
                    "[fn64-shell] bridge reports {} sections",
                    registration.reported_count()
                );
                let resident_count: usize = knobs.boot.effective_resident_sections(manifest);
                for section_key in 0..resident_count {
                    if let Some(idx) = registration.registry_index(section_key) {
                        fn64_abi::set_section_loaded(idx);
                    }
                }
                let resident_sections: Vec<_> = registration
                    .sections()
                    .iter()
                    .take(resident_count)
                    .map(|section| (section.rom_addr, section.ram_addr, section.size))
                    .collect();
                fn64_boot_harness::seed_resident_sections(
                    &mut rdram,
                    &rom_bytes,
                    &resident_sections,
                );
            }
            #[cfg(fn64_cpu_runtime)]
            {
                let section_indices: Vec<_> = recompiled::RECOMPILED_SECTION_GEOMETRY
                    .iter()
                    .map(|&(rom_addr, ram_addr, size)| {
                        fn64_abi::register_recompiled_section(rom_addr, ram_addr, size)
                    })
                    .collect();
                for &section_key in &[0usize, 1, 2] {
                    fn64_abi::set_section_loaded(section_indices[section_key]);
                }
                fn64_boot_harness::seed_resident_sections(
                    &mut rdram,
                    &rom_bytes,
                    &recompiled::RECOMPILED_SECTION_GEOMETRY[..3],
                );
                println!(
                    "[fn64-shell] registered {} recompiled section geometries; marked 0/1/2 resident",
                    section_indices.len()
                );
            }

            // The typed IPL standard owns both VI and AI clocks. The nominal
            // NTSC interval bootstraps the first field; OSViMode H/V timing
            // replaces it when the mode latches.
            fn64_abi::configure_tv_type(tv_type);

            #[cfg(fn64_cpu_runtime)]
            let (boot_context, boot_context_sha256_hex) = {
                let path = knobs.boot_context.clone().unwrap_or_else(|| {
                    panic!(
                        "fn64-shell: the rs lane needs an identity-checked IPL3 boot context. \
                         Pass --boot-context <path>, set `boot-context` in fn64.toml, or export \
                         FN64_BOOT_CONTEXT=<path>."
                    )
                });
                let bc_bytes = std::fs::read(&path).unwrap_or_else(|error| {
                    panic!(
                        "fn64-shell: failed to read boot context {}: {error}",
                        path.display()
                    )
                });
                let context = fn64_boot_harness::parse_boot_context(&bc_bytes, &rom_bytes, tv_type)
                    .unwrap_or_else(|error| {
                        panic!(
                            "fn64-shell: rejected boot context {}: {error}",
                            path.display()
                        )
                    });
                if let Some(manifest) = manifest {
                    let bc_tv = match context.region.tv_standard {
                        fn64_cpu_runtime::BootTvStandard::Ntsc => fn64_boot_harness::TvType::Ntsc,
                        fn64_cpu_runtime::BootTvStandard::Pal => fn64_boot_harness::TvType::Pal,
                        fn64_cpu_runtime::BootTvStandard::Mpal => fn64_boot_harness::TvType::Mpal,
                    };
                    let bc_rom_sha = context.normalized_rom_sha256.to_string();
                    manifest
                        .validate_runtime_boot(
                            identity.id(),
                            Some(&bc_bytes),
                            Some(&bc_rom_sha),
                            Some(bc_tv),
                        )
                        .unwrap_or_else(|err| {
                            panic!(
                                "fn64-shell: compiled title manifest rejected boot context: {err}"
                            )
                        });
                }
                let bc_sha_hex = {
                    use sha2::Digest as _;
                    crate::flight_recorder::encode_hex(&sha2::Sha256::digest(&bc_bytes))
                };
                if knobs.netplay.is_some() || knobs.field_replay.is_some() {
                    use sha2::Digest as _;
                    netplay_boot_policy.extend(sha2::Sha256::digest(&bc_bytes));
                }
                println!(
                    "[fn64-shell] restored identity-checked IPL3 CPU context from {}",
                    path.display()
                );
                (context, Some(bc_sha_hex))
            };
            #[cfg(not(fn64_cpu_runtime))]
            let boot_context_sha256_hex: Option<String> = None;

            if let Some((bundle, _)) = offline_flight.as_ref() {
                crate::flight_recorder::video::validate_bundle_against_linked_title(
                    &bundle.manifest,
                    identity.id(),
                    tv_type,
                    save_chip.save_type(),
                    boot_context_sha256_hex.as_deref(),
                )?;
                let snapshot = bundle.boot_save_snapshot()?;
                let storage = crate::flight_recorder::video::build_offline_save_storage(
                    save_chip.save_type(),
                    snapshot.as_deref(),
                )?;
                crate::title::install_save_for_chip(save_chip, storage);
            }

            #[cfg(fn64_game_linked)]
            let rdram_ptr = rdram.as_mut_ptr();

            // Render backend selection (same contract as oot-boot):
            // `--render rt64` uses the RT64 static backend (the eyes-verified
            // faithful renderer; requires the `rt64` feature), which writes
            // its frame back into the rdram VI framebuffer we present. The
            // default remains the software ReferenceBackend (the CI oracle).
            //
            // The request is now a typed `RenderBackendKind`, so the old
            // "unknown FN64_RENDER=..., using ReferenceBackend" warning branch
            // is gone: clap rejects an unrecognized `--render` value at parse
            // time, naming the three that exist, instead of accepting it and
            // quietly running something else.
            use fn64_render::RenderBackend as _;
            let create_reference = || -> Box<dyn fn64_render::FullBackend> {
                let mut backend = fn64_render_reference::ReferenceBackend::new()
                    .with_f3dex2()
                    .with_clear_color([0, 0, 0, 255]);
                if let Err(e) = backend.create(&fn64_render::RenderConfig::for_tv(
                    FB_WIDTH as u32,
                    FB_HEIGHT as u32,
                    tv_type,
                )) {
                    eprintln!("[fn64-shell] WARNING: render backend create() failed: {e}");
                }
                Box::new(backend)
            };
            let requested_renderer = knobs.render.backend;
            // `wgpu` additionally yields the ABI-side half of `WgpuBackend`'s
            // role split. `set_raw_dpc_session`'s own doc names "a shell or
            // test harness, never `fn64-abi` itself" as the caller that must
            // register it: without it `try_dispatch_raw_dpc_via_session`
            // (`rsp_commit.rs`) early-returns `None` and the raw-DPC seam this
            // backend implements is never reached. Order against
            // `set_render_backend` is immaterial -- `set_render_backend_with_policy`
            // never touches `RAW_DPC_SESSION` -- so the doc's "first or in the
            // same setup step" is a pairing-provenance rule, honored here by
            // taking both halves from one `try_new`.
            let mut raw_dpc_session: Option<fn64_render::RawDpcAbiSession> = None;
            let mut wgpu_control: Option<fn64_render_wgpu::PresentationGeometryControl> = None;
            enum RenderBackendRegistration {
                Local(Box<dyn fn64_render::FullBackend>),
                Threaded(Box<dyn fn64_render::FullBackend + Send>),
            }
            let (render_backend, active_renderer): (RenderBackendRegistration, &'static str) =
                if requested_renderer == crate::cli::RenderBackendKind::Wgpu {
                    match fn64_render_wgpu::WgpuBackend::try_new_with_knobs(&knobs.render.wgpu) {
                        Ok((mut backend, session)) => {
                            backend
                                .enable_presented_post_vi_field_delivery()
                                .unwrap_or_else(|error| {
                                    panic!("WgpuBackend post-VI delivery unavailable: {error}")
                                });
                            match backend.create(&fn64_render::RenderConfig::for_tv(
                                FB_WIDTH as u32,
                                FB_HEIGHT as u32,
                                tv_type,
                            )) {
                                Ok(()) => {
                                    let control = backend.presentation_geometry_control();
                                    match fn64_render_wgpu::RomSha256::try_new(identity.id()) {
                                        Ok(rom_sha) => {
                                            let textures_root = profile_paths.textures_dir();
                                            let mut tex_cfg =
                                                fn64_render_wgpu::TexturePackConfig::for_rom(
                                                    &textures_root,
                                                    &rom_sha,
                                                );
                                            #[cfg(not(fn64_game_linked))]
                                            let has_staged_mod_pack = staged_mod_texture_pack.is_some();
                                            #[cfg(fn64_game_linked)]
                                            let has_staged_mod_pack = false;
                                            tex_cfg.overrides_enabled = if mod_profile_pinned {
                                                false
                                            } else {
                                                knobs.debug.hd_textures
                                            };
                                            if let Some(path) = knobs
                                                .hd_texture_pack
                                                .as_ref()
                                                .filter(|_| !mod_profile_pinned)
                                            {
                                                tex_cfg.override_dir.clone_from(path);
                                            } else if !mod_profile_pinned {
                                                if let Some(persisted) =
                                                    window::textures::load_persisted_pack_for_rom(
                                                        &textures_root,
                                                        &rom_sha,
                                                    )
                                                {
                                                    if persisted.active_pack_path.exists() {
                                                        tex_cfg.override_dir =
                                                            persisted.active_pack_path;
                                                        tex_cfg.overrides_enabled =
                                                            persisted.overrides_enabled;
                                                    } else {
                                                        eprintln!(
                                                            "[fn64-shell] WARNING: persisted texture pack {} no longer exists; falling back to default folder",
                                                            persisted.active_pack_path.display()
                                                        );
                                                    }
                                                }
                                            }
                                            let export = knobs.debug.rt64_dump_dir.as_ref();
                                            tex_cfg.dump_enabled =
                                                knobs.debug.dump_textures && export.is_none();
                                            let setup = if knobs.debug.watch_textures
                                                && !mod_profile_pinned
                                            {
                                                control.texture_pack().configure_watched(tex_cfg)
                                            } else {
                                                control.configure_texture_pack(tex_cfg)
                                            };
                                            if let Some(dir) = export {
                                                if let Err(err) = control
                                                    .texture_pack()
                                                    .set_rt64_dump_dir(dir.clone())
                                                {
                                                    eprintln!("[fn64-shell] WARNING: RT64 texture dump disabled: {err}");
                                                }
                                            }
                                            match setup {
                                                Ok(indexed) if indexed > 0 => {
                                                    eprintln!(
                                                        "[fn64-shell] indexed {indexed} HD texture override(s) for {}",
                                                        rom_sha.as_str()
                                                    );
                                                }
                                                Ok(_) => {}
                                                Err(err) => {
                                                    if has_staged_mod_pack {
                                                        eprintln!(
                                                            "[fn64-shell] mod-profile texture pack setup failed: {err}"
                                                        );
                                                        std::process::exit(1);
                                                    }
                                                    eprintln!(
                                                        "[fn64-shell] WARNING: texture pack setup failed: {err}"
                                                    );
                                                }
                                            }
                                            #[cfg(not(fn64_game_linked))]
                                            if let Some(staged) = staged_mod_texture_pack.take() {
                                                match control.commit_staged_texture_pack(staged) {
                                                    Ok(report) => {
                                                        control.set_texture_overrides_enabled(true);
                                                        eprintln!(
                                                            "[fn64-shell] mod-profile activated {} verified texture override(s) for {}",
                                                            report.matched.len(),
                                                            rom_sha.as_str()
                                                        );
                                                    }
                                                    Err(err) => {
                                                        eprintln!(
                                                            "[fn64-shell] mod-profile texture pack activation failed: {err}"
                                                        );
                                                        std::process::exit(1);
                                                    }
                                                }
                                            }
                                        }
                                        Err(err) => {
                                            #[cfg(not(fn64_game_linked))]
                                            if staged_mod_texture_pack.is_some() {
                                                eprintln!(
                                                    "[fn64-shell] mod-profile cannot configure texture pack for ROM id {:?}: {err}",
                                                    identity.id()
                                                );
                                                std::process::exit(1);
                                            }
                                            eprintln!(
                                                "[fn64-shell] WARNING: cannot configure texture pack for ROM id {:?}: {err}",
                                                identity.id()
                                            );
                                        }
                                    }
                                    control.set_texture_hot_replacement_pinned(mod_profile_pinned);
                                    control.set_frame_rate_target(
                                        video.effective_frame_rate().presentation(),
                                    );
                                    video.interpolation_control = Some(control.interpolation());
                                    if video.effective_frame_rate()
                                        != crate::video_config::FrameRateTarget::Native
                                    {
                                        let compat = control.frame_rate_compatibility();
                                        println!(
                                            "[fn64-shell] frame rate target: {} ({}: {})",
                                            video.effective_frame_rate().label(),
                                            compat.short_badge(),
                                            compat.detail_text()
                                        );
                                    }
                                    if let Some(hook) = title_settings.interpolation_hook() {
                                        if let Err(err) = control.set_interpolation_hook(Some(hook))
                                        {
                                            eprintln!(
                                                "[fn64-shell] WARNING: transform interpolation hook setup failed: {err}"
                                            );
                                        }
                                    }
                                    // Every wgpu title can upscale its geometry;
                                    // only the camera needs a title profile.
                                    video.geometry_control = Some(control.clone());
                                    video.apply_resolution();
                                    wgpu_control = Some(control);
                                    raw_dpc_session = Some(session);
                                    (
                                        RenderBackendRegistration::Threaded(Box::new(backend)),
                                        "wgpu",
                                    )
                                }
                                Err(error) => {
                                    eprintln!(
                                    "[fn64-shell] WARNING: WgpuBackend create failed ({error}); \
                                     falling back to the ReferenceBackend oracle"
                                );
                                    (
                                        RenderBackendRegistration::Local(create_reference()),
                                        "reference-fallback",
                                    )
                                }
                            }
                        }
                        Err(error) => {
                            eprintln!(
                                "[fn64-shell] WARNING: WgpuBackend construction failed ({error}); \
                             falling back to the ReferenceBackend oracle"
                            );
                            (
                                RenderBackendRegistration::Local(create_reference()),
                                "reference-fallback",
                            )
                        }
                    }
                } else if requested_renderer == crate::cli::RenderBackendKind::Rt64 {
                    let mut backend = fn64_render_rt64::Rt64Backend::new();
                    match backend.create(&fn64_render::RenderConfig::for_tv(
                        FB_WIDTH as u32,
                        FB_HEIGHT as u32,
                        tv_type,
                    )) {
                        Ok(()) => (RenderBackendRegistration::Local(Box::new(backend)), "rt64"),
                        Err(error) => {
                            eprintln!(
                                "[fn64-shell] WARNING: RT64 create failed ({error}); falling back \
                             to the ReferenceBackend oracle"
                            );
                            (
                                RenderBackendRegistration::Local(create_reference()),
                                "reference-fallback",
                            )
                        }
                    }
                } else {
                    (
                        RenderBackendRegistration::Local(create_reference()),
                        "reference",
                    )
                };
            #[cfg(not(fn64_game_linked))]
            if staged_mod_texture_pack.is_some() {
                eprintln!(
                    "[fn64-shell] mod profile declares a texture pack, but wgpu renderer did not initialize (active: {active_renderer}); aborting launch"
                );
                std::process::exit(1);
            }
            if knobs
                .video
                .render_scale
                .is_some_and(|scale| scale != crate::video_config::RenderResolution::Native)
                && video.geometry_control.is_none()
            {
                panic!("fn64-shell: --render-scale above 1 needs the wgpu renderer");
            }
            match render_backend {
                RenderBackendRegistration::Local(backend) => {
                    fn64_abi::set_render_backend(backend, rdram_len)
                }
                RenderBackendRegistration::Threaded(backend) => {
                    fn64_abi::set_threaded_render_backend(backend, rdram_len)
                }
            }
            if let Some(session) = raw_dpc_session {
                fn64_abi::set_raw_dpc_session(session);
                println!(
                    "[fn64-shell] raw-DPC session registered (wgpu plan/execute/publish seam)"
                );
            }
            if active_renderer == "reference-fallback" {
                crate::diagnostics_export::record(crate::diagnostics_export::Event::RendererFailed);
                crate::runtime_log::warn(
                    "video",
                    format!(
                        "renderer_fallback requested={} active={active_renderer}",
                        knobs.render.backend.as_str()
                    ),
                );
            }
            let sha8 = &identity.id()[..8.min(identity.id().len())];
            let launch_lane = if cfg!(fn64_game_linked) {
                "Native AOT"
            } else if initial_dynamic_fallback {
                "Instant Play"
            } else {
                "Native AOT"
            };
            crate::runtime_log::info(
                "game",
                format!(
                    "rom_launch sha8={sha8} lane={launch_lane} renderer={active_renderer} netplay={}",
                    knobs.netplay.is_some()
                ),
            );
            println!("[fn64-shell] render backend registered ({active_renderer}, 320x240)");
            // The banner again, now that the renderer is a RESOLVED fact
            // rather than a request -- this is the copy that answers "what am
            // I actually running", including a silent fallback.
            println!("{}", crate::stack::banner(knobs, Some(active_renderer)));

            // Audio OUTPUT path: a live cpal output stream. This is the
            // shell's audio deliverable -- samples produced by M_AUDTASK and
            // submitted through osAiSetNextBuffer flow here. Gated so a headless/CI env with no audio
            // device doesn't abort; a create() failure is logged, not fatal.
            // The negotiated stream rate is logged by wire_audio; it does not
            // drive VI pacing or guest-visible AI DMA state.
            let isolated_config_dir = profile_paths
                .is_isolated()
                .then(|| profile_paths.config_dir())
                .flatten();
            let audio = crate::audio_config::AudioConfig::load_in_with_overrides(
                isolated_config_dir,
                knobs.session_audio_overrides(profile_paths.config_dir()),
            );
            let offline_bundle_for_input = offline_flight.as_ref().map(|(bundle, _)| *bundle);
            let (audio_controls, fast_forward_audio, play_audio_metrics) =
                if let Some((_, mut offline_audio)) = offline_flight.take() {
                    use fn64_audio::AudioBackend as _;
                    offline_audio
                        .create(&fn64_audio::AudioConfig::new(
                            crate::flight_recorder::video::DEFAULT_OUTPUT_AUDIO_SAMPLE_RATE_HZ,
                            2,
                        ))
                        .map_err(|err| {
                            crate::flight_recorder::video::OfflineVideoError::AudioBackendError(
                                err.to_string(),
                            )
                        })?;
                    fn64_abi::set_audio_backend(Box::new(offline_audio), rdram_len);
                    (None, None, None)
                } else {
                    wire_audio(
                        knobs.audio.enabled,
                        rdram_len,
                        presentation_trace.is_enabled(),
                        audio_underrun_seq.is_enabled(),
                        play_script_active,
                        &audio,
                    )
                };
            let audio_pack_hook = title_settings.audio_pack_hook();
            let rich_presence_hook = title_settings.rich_presence_hook();
            let achievement_hook = title_settings.achievement_hook();
            let rdram_watcher_driver = if rich_presence_hook.is_some() || achievement_hook.is_some()
            {
                let driver = crate::rich_presence::RdramWatcherDriver::try_new(
                    rich_presence_hook,
                    achievement_hook,
                    Box::new(crate::rich_presence::NoopWatcherSink),
                )
                .unwrap_or_else(|err| {
                    panic!("fn64-shell: invalid Rich Presence / achievement RDRAM watch spec: {err}")
                });
                Some(driver)
            } else {
                None
            };
            let audio_pack_driver = audio_controls.as_ref().and_then(|controls| {
                let mut pack_cfg = fn64_audio::AudioPackConfig::for_rom(
                    &profile_paths.audio_packs_dir(),
                    identity.id(),
                );
                pack_cfg.enabled = audio.custom_audio_pack_enabled;
                match fn64_audio::AudioPackLoader::start(pack_cfg, controls.clone()) {
                    Ok(loader) => {
                        let driver = crate::title::AudioPackDriver::new(
                            loader,
                            controls.clone(),
                            audio_pack_hook,
                        );
                        if driver.tracks_indexed() > 0 {
                            println!(
                                "[fn64-shell] custom audio pack indexed {} track(s) from {}",
                                driver.tracks_indexed(),
                                driver.pack_dir().display()
                            );
                        }
                        Some(driver)
                    }
                    Err(err) => {
                        eprintln!(
                            "[fn64-shell] custom audio pack unavailable ({err}) -- continuing with native game audio"
                        );
                        None
                    }
                }
            });

            configure_audio_tasks();

            // `--audio-priority` and its join budget configured the old
            // wall-clock VI join. Raw-DPC retirement is now one deterministic
            // emulated deadline (fn64-abi `task_dispatch` module doc): a VI
            // edge before it always re-presents the previous field and no
            // host budget exists. The knobs stay accepted so existing command
            // lines and `fn64.toml` files keep parsing; they select nothing.
            if !knobs.audio.priority {
                println!(
                    "[fn64-shell] --audio-priority false ignored: raw-DPC retirement is a \
                     deterministic emulated deadline"
                );
            }
            if let Some(ms) = knobs.audio.priority_join_budget_ms {
                println!(
                    "[fn64-shell] audio-priority VI join budget {ms}ms ignored: no host join \
                     budget exists"
                );
            }

            let saves_dir = profile_paths
                .saves_dir_at_game_start(knobs, isolated_storage || offline_bundle_for_input.is_some());

            // Taken before the Controller Pak: on Windows it waits for the process
            // this one replaces, which holds both.
            #[cfg(not(fn64_game_linked))]
            let states_lock = if knobs.netplay.is_some() {
                Err("Save states are disabled during netplay.".to_owned())
            } else if play_script_active {
                Err("Save states are disabled during play-script replay.".to_owned())
            } else {
                let rom_digest = crate::netplay::parse_hex(identity.id())
                    .expect("a game identity is its ROM's SHA-256");
                profile_paths
                    .has_saves_dir(knobs)
                    .map_err(Into::into)
                    .and_then(|()| {
                        if let Some(resolved) = resolved_mod_profile.as_ref() {
                            fn64_session::save_states::StatesLock::acquire_confined(
                                &resolved.child_profile_root,
                                &profile_paths.states_dir(),
                                rom_digest,
                            )
                        } else {
                            fn64_session::save_states::StatesLock::acquire(
                                &profile_paths.states_dir(),
                                rom_digest,
                            )
                        }
                    })
                    .map_err(|error| crate::save_states::locked_out(&error))
            };

            let crate::controller_pak::StartingPak {
                file: controller_pak_file,
                pak: controller_pak,
                warning: no_controller_pak,
            } = crate::controller_pak::at_game_start(
                enable_controller_pak,
                isolated_storage,
                saves_dir,
                identity.id(),
                knobs.netplay.is_some(),
            )
            .unwrap_or_else(|reason| {
                eprintln!("[fn64-netplay] setup failed: {reason}");
                std::process::exit(1);
            });
            let controller_pak_file = controller_pak_file.map(std::rc::Rc::new);
            #[cfg(not(fn64_game_linked))]
            if mod_profile_pinned && enable_controller_pak && !capture && no_controller_pak.is_some()
            {
                eprintln!(
                    "[fn64-shell] mod-profile Controller Pak storage unavailable ({}); aborting launch",
                    no_controller_pak.as_deref().unwrap_or("unavailable")
                );
                std::process::exit(1);
            }

            let offline_replay = offline_bundle_for_input
                .map(|bundle| {
                    let ports = bundle.port_set()?;
                    for port in fn64_runtime::ControllerPort::ALL {
                        let state = if ports.contains(port) {
                            fn64_runtime::PortState::StandardControllerNoPak
                        } else {
                            fn64_runtime::PortState::Absent
                        };
                        fn64_abi::set_controller_port_state(port.index(), state);
                    }
                    crate::flight_recorder::video::install_flight_replay_input(bundle)
                })
                .transpose()?;
            let controller_replay = knobs.controller_replay.as_deref().map(|path| {
                crate::controller_replay::install(path).unwrap_or_else(|error| {
                    eprintln!(
                        "[fn64-shell] cannot replay controller schedule {}: {error}",
                        path.display()
                    );
                    std::process::exit(2)
                })
            });
            let play_script = knobs.play_script.as_ref().map(|ps| {
                let script = crate::play_script::PlayScript::load(
                    &ps.script,
                    play_script_raw_file_sha.as_deref(),
                )
                .unwrap_or_else(|error| {
                    eprintln!(
                        "[fn64-shell] cannot load play script {}: {error}",
                        ps.script.display()
                    );
                    std::process::exit(2)
                });
                crate::play_script::PlayScriptSession::install(
                    script,
                    ps.report.clone(),
                    ps.fields,
                    ps.play_window_start,
                    &ps.pin_fields,
                    knobs.audio.enabled && audio_controls.is_some(),
                    play_audio_metrics.clone(),
                )
                .unwrap_or_else(|error| {
                    eprintln!(
                        "[fn64-shell] invalid play script plan {}: {error}",
                        ps.script.display()
                    );
                    std::process::exit(2)
                })
            });
            #[cfg(not(fn64_game_linked))]
            let (mut save_states, save_state_board) = match states_lock {
                Ok(lock) => {
                    let save = crate::save_file::save_path_for_sha(
                        profile_paths.saves_dir(),
                        identity.id(),
                    );
                    let pak = controller_pak_file
                        .as_ref()
                        .map(std::rc::Rc::downgrade)
                        .unwrap_or_default();
                    let policy = if let (Some(receipt), Some(sim)) =
                        (mod_profile_receipt_digest, mod_profile_sim_policy)
                    {
                        let active_write_once = resolved_mod_profile
                            .as_ref()
                            .map(|p| p.active_write_once_sequences.clone())
                            .unwrap_or_default();
                        let mut policy = fn64_session::save_states::SaveStatePolicy::default()
                            .with_mod_profile(fn64_session::save_states::ModProfileStatePolicy {
                                receipt_sha256: receipt,
                                simulation_policy_sha256: sim,
                            })
                            .with_active_write_once_sequences(active_write_once);
                        if let Some(ext_digest) = resolved_mod_profile
                            .as_ref()
                            .and_then(|p| p.extension_digest)
                        {
                            policy = policy.with_extension_digest(*ext_digest.as_bytes());
                        }
                        policy
                    } else {
                        fn64_session::save_states::SaveStatePolicy::default()
                    };
                    let states = if mod_profile_pinned {
                        crate::save_states::SaveStates::open_confined_with_policy(
                            lock, save, pak, policy,
                        )
                        .unwrap_or_else(|error| {
                            eprintln!(
                                "[fn64-shell] mod-profile save-state confinement failed ({error}); aborting launch"
                            );
                            std::process::exit(1);
                        })
                    } else {
                        crate::save_states::SaveStates::open_with_policy(lock, save, pak, policy)
                    };
                    let board = states.board();
                    (Some(states), board)
                }
                Err(reason) => {
                    if mod_profile_pinned {
                        eprintln!(
                            "[fn64-shell] mod-profile save-state directory unavailable ({reason}); aborting launch"
                        );
                        std::process::exit(1);
                    }
                    let board = crate::save_states::SaveStateBoard::unavailable(reason.clone());
                    if knobs.netplay.is_none() {
                        board.post(reason, true);
                    }
                    (None, board)
                }
            };
            #[cfg(fn64_game_linked)]
            let save_state_board = crate::save_states::SaveStateBoard::unavailable(
                "Save states are only available in Instant Play (linked native builds keep guest stacks in native code).",
            );
            if let Some(warning) = no_controller_pak {
                save_state_board.warn(crate::save_states::Warning::PakUnused, warning);
            }
            if let Some(used) = volatile_save {
                cartridge_flush.is_volatile(used, &save_state_board);
            }
            if knobs.debug.isviewer {
                crate::isviewer::attach(std::io::stdout());
            }
            println!("[fn64-shell] booting thread 0 (recomp_entrypoint)...");
            #[cfg(fn64_cpu_runtime)]
            // SAFETY: `rdram` is owned by the returned Shell, which lives
            // until process exit (`clean_exit` terminates via `_exit`, so
            // no coroutine outlives it).
            unsafe {
                boot_rs_session(rdram_ptr, rdram.len(), boot_context);
            }
            #[cfg(all(fn64_game_linked, not(fn64_cpu_runtime)))]
            unsafe {
                fn64_abi::boot_thread0(
                    rdram_ptr,
                    rdram.len(),
                    crate::c_bridge::c_recomp_entrypoint(),
                    0,
                    crate::SHELL_BOOT_THREAD_PRIORITY,
                );
            }
            use crate::netplay::ExecutionLane;
            #[cfg(fn64_game_linked)]
            let lane = match knobs.recomp {
                crate::cli::RecompLane::C => ExecutionLane::LinkedC,
                crate::cli::RecompLane::Rs => ExecutionLane::LinkedRust,
            };
            #[cfg(not(fn64_game_linked))]
            let (parsed_memory_rules, expected_profile_rules_digest) =
                if let Some(resolved) = resolved_mod_profile.as_mut() {
                    (
                        resolved.memory_rules.take(),
                        resolved.expected_m1_rules_digest,
                    )
                } else if let Some(path) = knobs.memory_rules.as_deref() {
                    (
                        Some(crate::memory_rules::load_memory_rules_file(path).unwrap_or_else(
                            |error| {
                                eprintln!("[fn64-shell] {error}");
                                std::process::exit(2);
                            },
                        )),
                        None,
                    )
                } else if crate::should_autoload_offline_cheats(knobs) {
                    let cheats_path = profile_paths.offline_cheats_file(identity.id());
                    let loaded = match crate::memory_rules::load_active_offline_cheats(&cheats_path)
                    {
                        Ok(group) => group,
                        Err(error) => {
                            eprintln!(
                                "[fn64-shell] ignoring invalid offline cheats {}: {error}",
                                cheats_path.display()
                            );
                            None
                        }
                    };
                    (loaded, None)
                } else {
                    (None, None)
                };
            #[cfg(not(fn64_game_linked))]
            let (generated, lane) = crate::native_program::select(
                identity.id(),
                !knobs.no_native
                    && knobs.memory_rules.is_none()
                    && parsed_memory_rules.is_none()
                    && mod_profile_native_aot_eligible,
            );
            #[cfg(not(fn64_game_linked))]
            if !capture && knobs.is_interactive_desktop_play() && generated.is_none() {
                video.apply_dynamic_fallback_cap();
                video.apply_resolution();
            }
            #[cfg(not(fn64_game_linked))]
            let expected_provenance = if generated.is_some() {
                let mut expected = installed_rom
                    .rom()
                    .generated_provenance()
                    .unwrap_or_else(|error| {
                        eprintln!(
                            "[fn64-shell] native runner provenance invalid for {}: {error}",
                            rom_path.display()
                        );
                        std::process::exit(2);
                    });
                if let (
                    fn64_session::GeneratedProvenance::ModProfile { receipt_sha256, .. },
                    Some(pinned_hex),
                ) = (&mut expected, knobs.approved_mod_receipt.as_deref())
                {
                    *receipt_sha256 =
                        crate::mod_profile::parse_sha256_hex(pinned_hex).unwrap_or_else(|error| {
                            eprintln!(
                                "[fn64-shell] invalid pinned mod-profile receipt {pinned_hex}: {error}"
                            );
                            std::process::exit(2);
                        });
                }
                Some(expected)
            } else {
                None
            };
            #[cfg(not(fn64_game_linked))]
            if let (Some(_), Some(program)) = (&knobs.netplay, &generated) {
                netplay_boot_policy.extend(program.artifact.bytes());
            }
            #[cfg(not(fn64_game_linked))]
            println!(
                "[fn64-shell] engine: {}",
                match lane {
                    ExecutionLane::NativeOverlays =>
                        "native (compiled resident code and available native overlays, with dynamic fallback)",
                    ExecutionLane::NativeResident =>
                        "native (compiled resident code, with dynamic fallback)",
                    _ => "dynamic",
                }
            );
            #[cfg(not(fn64_game_linked))]
            installed_rom
                .start(fn64_session::StartOptions {
                    generated,
                    expected_provenance,
                    ..Default::default()
                })
                .unwrap_or_else(|error| {
                    panic!("fn64-shell: cannot start {}: {error}", rom_path.display())
                });
            #[cfg(not(fn64_game_linked))]
            if let Some(group) = parsed_memory_rules {
                let group_label = group.label().to_owned();
                let rule_count = group.rules().len();
                let digest = fn64_abi::memory_rules::install_rule_group(group).unwrap_or_else(
                    |error| {
                        eprintln!("[fn64-shell] memory rules activation refused: {error}");
                        std::process::exit(2);
                    },
                );
                if mod_profile_pinned && digest != expected_profile_rules_digest {
                    eprintln!(
                        "[fn64-shell] mod-profile installed memory-rules digest mismatch; aborting launch"
                    );
                    std::process::exit(2);
                }
                match digest {
                    Some(bytes) => {
                        let hex = crate::flight_recorder::encode_hex(&bytes);
                        println!(
                            "[fn64-shell] memory-rules: active group={group_label:?} \
                             rules={rule_count} manifest_sha256={hex}"
                        );
                    }
                    None => {
                        println!(
                            "[fn64-shell] memory-rules: loaded group={group_label:?} \
                             rules={rule_count} (no active simulation mutations; zero delta)"
                        );
                    }
                }
            }
            #[cfg(all(feature = "wasm-extensions", not(fn64_game_linked)))]
            if let Some(ext) = resolved_mod_profile
                .as_mut()
                .and_then(|resolved| resolved.extension.take())
            {
                let ext_prefix = ext.extension_digest.short_prefix();
                let ext_owner = ext.owner_package.clone();
                let (driver_config, adapter) = ext.into_runtime_parts();
                fn64_abi::extension::install_extension(driver_config, adapter).unwrap_or_else(
                    |error| {
                        eprintln!("[fn64-shell] WASM extension activation refused: {error}");
                        std::process::exit(2);
                    },
                );
                println!(
                    "[fn64-shell] wasm-extension: active owner={ext_owner} digest={ext_prefix}"
                );
            }
            #[cfg(not(fn64_game_linked))]
            let observed_store_dir = {
                let profile_allows_observed =
                    !mod_profile_pinned || mod_profile_native_aot_eligible;
                if knobs.is_attended()
                    && profile_allows_observed
                    && !knobs.trial_start
                    && knobs.netplay.is_none()
                    && knobs.memory_rules.is_none()
                    && (!cfg!(feature = "play-recording") || knobs.debug.record_flight.is_none())
                {
                    fn64_session::enable_observed_code_recording();
                    Some(
                        knobs
                            .profile_paths()
                            .aot_cache_dir()
                            .join(identity.id())
                            .join("observed"),
                    )
                } else {
                    fn64_session::disable_observed_code_recording();
                    None
                }
            };
            #[cfg(not(fn64_game_linked))]
            if let Some(states) = &mut save_states {
                states.refresh_slots();
                states.check_runtime_availability();
            }

            let present_cache_mode = framebuffer::PresentCacheMode::from_env_value(
                knobs.diagnostics.present_cache.as_deref(),
            );
            println!(
                "[fn64-shell] present-cache mode={} samples_dependencies={} \
                 suppresses_redraws={}",
                present_cache_mode.name(),
                present_cache_mode.samples_dependencies(),
                present_cache_mode.suppresses_redraw(true),
            );

            let port_count = manifest
                .map_or(4, |m| usize::from(m.port_count))
                .clamp(1, 4);
            // A hotplug can arrive between checking the mask and syncing the PIF.
            // During capture no second port may be admitted, even for one step.
            #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
            let port_count = if recorded_file.is_some() { 1 } else { port_count };
            let simulation_digest = |ports| {
                let renderer = if active_renderer == "wgpu" {
                    format!("{active_renderer}:{:?}", knobs.render.wgpu)
                } else {
                    active_renderer.to_owned()
                };
                let mut boot_policy = netplay_boot_policy.clone();
                if let Some(rules_digest) =
                    fn64_abi::memory_rules::active_simulation_rules_digest()
                {
                    boot_policy.extend_from_slice(&rules_digest);
                }
                let settings = crate::netplay::SimulationSettings {
                    title_digest: Some(digest),
                    ports,
                    controller_pak: enable_controller_pak,
                    lane,
                    renderer: &renderer,
                    boot_policy: &boot_policy,
                    rdp_retirement: fn64_abi::rdp_retirement_policy(),
                    mod_profile_sim_policy,
                };
                settings.digest()
            };
            #[cfg(fn64_game_linked)]
            let replay_identity = replay_file_sha.map(|file| {
                let ports = fn64_runtime::ControllerPortSet::from_ports([
                    fn64_runtime::ControllerPort::PORT_1,
                ]);
                let stamp = lane.replay_stamp(&file, *simulation_digest(ports).as_bytes());
                (file, stamp)
            });
            let netplay = knobs.netplay.map(|config| {
                if let Some(excess) = config
                    .ports()
                    .iter()
                    .find(|port| port.index() >= port_count)
                {
                    eprintln!(
                        "[fn64-netplay] setup failed: port {} exceeds linked title port_count={port_count}",
                        excess.index() + 1
                    );
                    std::process::exit(2);
                }
                let install = || -> Result<NetplaySession, NetplayError> {
                    let rom_sha256 = crate::netplay::parse_hex(identity.id())
                        .expect("validated game identity is a SHA-256");
                    if let Some(view) = room_view {
                        if view.game.as_ref().map(|g| g.rom_sha256.0) != Some(rom_sha256) {
                            return Err(NetplayError::HandshakeConfig);
                        }
                    }
                    let offer = || config.handshake(fn64_net::SemanticIdentity {
                        rom_sha256,
                        tv_type,
                        save_type: crate::netplay::save_type_mode(save_chip),
                        simulation_settings: simulation_digest(config.ports()),
                    });
                    match room_view.and_then(|view| view.cheats.synced()) {
                        Some(cheats) => NetplaySession::install_room(config, cheats, offer),
                        None => NetplaySession::install(config, offer()),
                    }
                };
                install().unwrap_or_else(|error| {
                    eprintln!("[fn64-netplay] setup failed: {error}");
                    std::process::exit(1);
                })
            });

            let applied_port_mask = if controller_replay.is_none()
                && play_script.is_none()
                && netplay.is_none()
                && offline_replay.is_none()
            {
                sync_pif_ports(
                    0,
                    port_mask.load_mask(),
                    port_count,
                    fn64_abi::set_controller_port_state,
                )
            } else {
                0
            };

            // Live port synchronization keeps P1 connected after startup.
            if let Some(pak) = controller_pak {
                fn64_abi::attach_controller_pak(0, pak);
            } else if active_p1_accessory
                == crate::cartridge_accessories::PortOneAccessory::None
                && controller_replay.is_none()
                && play_script.is_none()
                && netplay.is_none()
                && offline_replay.is_none()
            {
                fn64_abi::set_controller_port_state(
                    0,
                    fn64_runtime::PortState::StandardControllerNoPak,
                );
            }
            accessories.set_active_p1(
                active_p1_accessory.encode(),
                controller_pak_file.is_some(),
            );

            #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
            let recording = knobs.debug.record_flight.as_ref().map(|path| {
                let control = wgpu_control.as_ref().expect("recording needs wgpu");
                control.set_vi_edge_blanking(false);
                recording::Recording::start(
                    path,
                    identity.id(),
                    recorded_file.as_deref().expect("recording digest"),
                    save_chip.save_type(),
                    enable_controller_pak,
                    recording::Engine::from_lane(lane),
                )
                .unwrap_or_else(|err| {
                    eprintln!("Could not create a new recording ({}). Check the folder and free space.", err.kind());
                    std::process::exit(2)
                })
            });
            let flight_recorder = if should_init_flight_recorder(knobs, mod_profile_pinned) {
                let export_dir = profile_paths.bug_reports_dir();
                let sim_digest =
                    crate::flight_recorder::encode_hex(&title_settings.simulation_digest());
                let manifest = crate::flight_recorder::FlightManifest {
                    title_id: identity.display_title().to_owned(),
                    normalized_rom_sha256: identity.id().to_owned(),
                    boot_context_sha256: boot_context_sha256_hex.clone(),
                    save_type: crate::flight_recorder::video::canonical_save_type_name(
                        save_chip.save_type(),
                    )
                    .to_owned(),
                    tv_type: match tv_type {
                        fn64_boot_harness::TvType::Pal => "pal",
                        fn64_boot_harness::TvType::Ntsc => "ntsc",
                        fn64_boot_harness::TvType::Mpal => "mpal",
                    }
                    .to_owned(),
                };
                let policies = crate::flight_recorder::FlightPolicyIds {
                    rdp_retirement_policy: fn64_abi::rdp_retirement_policy().as_str().to_owned(),
                    audio_policy: if knobs.audio.enabled {
                        "lle-deterministic-v1".to_owned()
                    } else {
                        "disabled".to_owned()
                    },
                    simulation_settings_digest_sha256: sim_digest,
                    widescreen_profile_id: crate::widescreen::profile_id().map(str::to_owned),
                    memory_rules_digest_sha256:
                        fn64_abi::memory_rules::active_simulation_rules_digest_hex(),
                };
                Some(crate::flight_recorder::FlightRecorderSession::new(
                    manifest,
                    policies,
                    None,
                    fn64_runtime::NetplaySessionId::from_bytes(*b"FN64SHELLFLIGHT1"),
                    fn64_runtime::ControllerPortSet::from_ports([
                        fn64_runtime::ControllerPort::PORT_1,
                    ]),
                    export_dir,
                    knobs.debug.record_flight.clone(),
                    knobs.debug.record_flight.is_some(),
                ))
            } else {
                None
            };

            let capture_mode = capture || offline_replay.is_some();
            let mut shell = BootedShell::new(Shell {
                #[cfg(fn64_game_linked)]
                replay_identity,
                save_chip,
                controller_replay,
                play_script,
                play_audio_metrics,
                play_script_field_audio_obs: Vec::new(),
                play_script_field_audio_dropped: 0,
                play_last_ai_buffers: fn64_abi::audio_output_stats().ai_buffers,
                #[cfg(any(fn64_runtime_rom, fn64_cpu_runtime))]
                play_pre_cpu_receipt: None,
                #[cfg(any(fn64_runtime_rom, fn64_cpu_runtime))]
                play_window_cpu_receipt: None,
                play_end_canonical: 0,
                play_end_batched_idle: 0,
                play_staged_hd_source: None,
                play_staged_native_sig: None,
                play_staged_resident_sig: None,
                play_execution_lane: lane,
                netplay,
                in_flight_field: None,
                boot_held_advance: None,
                netplay_was_stalled: knobs.netplay.is_some(),
                save_state_board,
                #[cfg(not(fn64_game_linked))]
                save_states,
                #[cfg(not(fn64_game_linked))]
                quick_launch: crate::quick_launch::Launch::new(knobs.quick_launch_allowed()),
                stall_fade: Default::default(),
                identity,
                title_settings: Some(title_settings),
                #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
                recording,
                flight_recorder,
                wgpu_control,
                vi_standard: match tv_type {
                    fn64_boot_harness::TvType::Pal => fn64_render_wgpu::ViStandard::Pal50,
                    fn64_boot_harness::TvType::Ntsc | fn64_boot_harness::TvType::Mpal => {
                        fn64_render_wgpu::ViStandard::Ntsc60
                    }
                },
                last_interp_swap_count: 0,
                interp_capture_error_logged: false,
                controller_pak_file: controller_pak_file
                    .as_ref()
                    .map(std::rc::Rc::downgrade)
                    .unwrap_or_default(),
                controller_pak_flush: Default::default(),
                cartridge_flush,
                _save_lock: save_lock,
                #[cfg(fn64_game_linked)]
                rdram: GuestRdram::shell_owned(rdram),
                #[cfg(not(fn64_game_linked))]
                rdram: GuestRdram::abi_owned(),
                pad_latch,
                mouse_latch,
                field_mouse_input: (0, 0, 0),
                port_mask,
                port_count,
                applied_port_mask,
                last_pushed_pads: [(0, 0, 0); 4],
                rumble_latch,
                fast_forward_latch,
                fast_forward_active: false,
                fast_forward_present_gate: crate::timing::FastForwardPresentGate::new(),
                fast_forward_audio,
                capture_mode,
                accessories,
                audio,
                audio_controls,
                audio_pack_driver,
                rdram_watcher_driver,
                last_watcher_swap_count: 0,
                video,
                ui: UiState::default(),
                started: false,
                worker_presentation: false,
                frame_seq: 0,
                last_presented: None,
                last_swap_count: 0,
                rgba: vec![0u8; FB_WIDTH * FB_HEIGHT * 4],
                present_cache: framebuffer::PresentCache::default(),
                present_cache_mode,
                fb_width: FB_WIDTH,
                staged_render_scale: 1,
                staged_scale_fallback: None,
                geometry_playback: Default::default(),
                field_history: Default::default(),
                geometry_submitted: [0; 3],
                distinct_geometry_submitted: [0; 3],
                staged_geometry_field: None,
                last_geometry_submission: None,
                fb_height: FB_HEIGHT,
                guest_source_size: (FB_WIDTH as u32, FB_HEIGHT as u32),
                rgba_holds_a_frame: false,
                last_resident_post_vi: None,
                screenshotter: crate::screenshot::Screenshotter::new(),
                boot_art: knobs.rom.clone().filter(|_| {
                    knobs.players_game
                        && knobs.netplay.is_none()
                        && !capture_mode
                        && !play_script_active
                        && !mod_profile_pinned
                }),
                reported_first_frame: false,
                heartbeat_cadence: HeartbeatCadence::default(),
                last_reported_seq: 0,
                drain_reports_on_exit: false,
                frame_trip: crate::frame_trip::FrameTrip::from_knobs(&knobs.diagnostics.sinks),
                frame_trip_verdict: None,
                exit_code: None,
                guest_crash: None,
                frame_dump_dir: knobs.diagnostics.frame_dump.clone(),
                last_presented_source_generation: None,
                last_presented_post_vi_generation: None,
                emulated_wall_clock: None,
                last_pump_started: None,
                frame_intervals: TimingWindow::default(),
                pumps_over_budget: 0,
                pump_times: TimingWindow::default(),
                session_perf: crate::runtime_log::SessionPerfTracker::new(),
                present_times: TimingWindow::default(),
                pump_steps_total: 0,
                pump_steps_max: 0,
                pump_step_samples: 0,
                last_audio_underrun_sample_slots: 0,
                last_audio_contention_sample_slots: 0,
                last_audio_late_callbacks: 0,
                reported_audio_sync_landmark: false,
                audio_sync_landmark: None,
                video_sync_probe: VideoSyncProbe::from_knobs(&knobs.diagnostics.sinks),
                video_sync_landmark: None,
                reported_av_sync_pair: false,
                av_sync_frame_dump_dir: knobs.diagnostics.sinks.av_sync_frame_dump.clone(),
                #[cfg(not(fn64_game_linked))]
                early_play: Default::default(),
                #[cfg(not(fn64_game_linked))]
                observed_store_dir,
                #[cfg(not(fn64_game_linked))]
                observed_plan_updated: false,
                perf: crate::perf::Recorder::new(lane, knobs.diagnostics.perf_probe),
                perf_report: knobs.diagnostics.perf_report.clone(),
                audio_enabled: knobs.audio.enabled,
                pump_census: crate::pump_census::PumpCensus::new(),
                exit_path: "platform-loop-exiting",
                device_timing_trace,
                presentation_trace,
                audio_underrun_seq,
                render_observation_scratch: Vec::new(),
                render_dp_completion_observation_scratch: Vec::new(),
                render_dp_incomplete_observation_scratch: Vec::new(),
                guest_task_observation_scratch: Vec::new(),
                vi_scanout_observation_scratch: Vec::new(),
                audio_underrun_observation_scratch: Vec::new(),
                audio_buffer_observation_scratch: Vec::new(),
                process_exit_prepared: false,
                active_renderer,
                effective_profile_paths: profile_paths,
                mod_profile_pinned,
                hud_timing: crate::stack::HudTiming::default(),
            });
            shell.sync_fast_forward(std::time::Instant::now());
            let abi = AbiTeardown::arm(LiveAbiTeardown {
                mounted_cartridge,
                controller_pak_file,
            });
            Ok((shell, abi, offline_replay))
        }

        fn update_video(&mut self, video: crate::video_config::VideoConfig) {
            // The window owns the settings (and is the sole live writer
            // to `interpolation_control` after boot, preventing queued
            // `EmuCommand::Video` messages from transiently reverting a
            // rapid double-F6 toggle); this thread owns the per-field
            // camera derived from guest state.
            let field_camera = self.video.field_camera;
            self.video = video;
            self.video.field_camera = field_camera;
            if self.video.interpolation_control.is_none() {
                if let Some(ctrl) = &self.wgpu_control {
                    ctrl.set_frame_rate_target(self.video.effective_frame_rate().presentation());
                }
            }
        }

        fn pump_one_frame(&mut self) -> RetraceOutcome {
            // Headless linked play has no window loop to service a stopped
            // beam. Run the same pre-VI steps until an edge exists again.
            #[cfg(fn64_game_linked)]
            if !field_ends_at_vi_edge() {
                for _ in 0..STEPS_PER_PUMP {
                    if fn64_abi::next_vi_deadline().is_some()
                        || (fn64_abi::next_runnable_priority().is_none()
                            && fn64_abi::next_device_deadline().is_none())
                    {
                        break;
                    }
                    self.boot_step().expect("headless boot has no netplay session");
                }
            }
            self.pump_field()
                .expect("headless field pump has no netplay session")
                .expect("headless field pump cannot stall on netplay")
        }

        fn sample_netplay_pad(
            config: crate::netplay::NetplayConfig,
            latch: &PadLatch,
            port: fn64_runtime::ControllerPort,
        ) -> fn64_runtime::ContInput {
            let slot = config
                .local_pad_slot(port)
                .expect("sampled port must belong to local peer");
            let (button, stick_x, stick_y) = latch.load_port(slot);
            fn64_runtime::ContInput {
                button,
                stick_x,
                stick_y,
            }
        }

        fn after_advance(&mut self) -> Result<AdvanceDisposition, NetplayError> {
            match &mut self.netplay {
                Some(netplay) => {
                    let config = *netplay.config();
                    netplay.on_after_advance(|port| {
                        Self::sample_netplay_pad(config, &self.pad_latch, port)
                    })
                }
                None => Ok(AdvanceDisposition::Ready),
            }
        }

        fn advance_device(
            &mut self,
            target: u64,
        ) -> Result<(bool, AdvanceDisposition), PumpError> {
            let advance = {
                let _phase =
                    fn64_abi::host_execution_phase(fn64_audio::HostExecutionPhase::DeviceAdvance);
                fn64_abi::try_advance_virtual_time(target)?
            };
            #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
            self.observe_play(true);
            Ok((
                advance.controller_input_wait().is_none(),
                self.after_advance()?,
            ))
        }

        /// Complete an ABI-held time target raised inside a prior `run_one_step`
        /// without executing another guest step or stepping an HLE render chunk.
        fn resume_held_step_wait(&mut self) -> Result<AdvanceDisposition, PumpError> {
            let _advance = {
                let _phase =
                    fn64_abi::host_execution_phase(fn64_audio::HostExecutionPhase::DeviceAdvance);
                fn64_abi::try_resume_held_controller_time_target()?
            };
            Ok(self.after_advance()?)
        }

        /// One field of the guest, by the rule its lane and clock allow.
        fn pump_field(&mut self) -> Result<Option<RetraceOutcome>, PumpError> {
            #[cfg(fn64_game_linked)]
            if !field_ends_at_vi_edge() {
                return self.pump_edge_then_drain();
            }
            self.pump_to_vi_edge()
        }

        fn live_mouse_input_allowed(&self) -> bool {
            #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
            let recording = self.recording.is_some();
            #[cfg(any(not(feature = "play-recording"), fn64_game_linked))]
            let recording = false;
            self.controller_replay.is_none()
                && self.play_script.is_none()
                && self.netplay.is_none()
                && !recording
                && !self.capture_mode
        }

        fn sync_live_ports(&mut self) {
            if self.controller_replay.is_none()
                && self.play_script.is_none()
                && self.netplay.is_none()
            {
                self.applied_port_mask = sync_pif_ports(
                    self.applied_port_mask,
                    self.port_mask.load_mask(),
                    self.port_count,
                    fn64_abi::set_controller_port_state,
                );
            }
        }

        fn prepare_field_live_input(&mut self) {
            self.sync_live_ports();
            let live_mouse = self.live_mouse_input_allowed();
            self.mouse_latch.set_accepts_live_input(live_mouse);
            if live_mouse {
                let (dx_q, dy_q) = self.mouse_latch.take_quantized_delta();
                self.field_mouse_input =
                    quantize_mouse_input(dx_q, dy_q, self.mouse_latch.load_config());
            } else {
                self.field_mouse_input = (0, 0, 0);
            }
        }

        /// One field that ends where the guest's execution carries the clock
        /// across a VI interrupt.
        ///
        /// [`Self::pump_edge_then_drain`] jumps to the VI edge and then drains
        /// the work it woke, which relies on host-scheduled guest threads going
        /// idle. A cartridge running its own kernel is one thread, its idle
        /// loop included, and on the issue clock an idle thread keeps the CPU.
        /// Neither quiesces, and jumping the clock would drop its CPU time.
        ///
        /// Under netplay the field can stop at a controller poll whose input has
        /// not arrived; it returns `None` and the next call resumes it.
        fn pump_to_vi_edge(&mut self) -> Result<Option<RetraceOutcome>, PumpError> {
            #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
            self.begin_play_pump();
            let vi_interrupts = || fn64_abi::device_trace_summary().vi_interrupts;
            let lockstep = self.netplay.is_some();
            let mut field = self.in_flight_field.take().unwrap_or_else(|| {
                self.prepare_field_live_input();
                InFlightFieldPump {
                    drain: RetraceDrain::new(fn64_abi::vi_swap_count()),
                    start_interval: fn64_abi::vi_field_interval(),
                    start_vi_interrupts: vi_interrupts(),
                    #[cfg(fn64_game_linked)]
                    retrace: None,
                    held_advance: None,
                }
            });
            loop {
                let disposition = if let Some(held) = field.held_advance {
                    let (HeldAdvance::Idle(target) | HeldAdvance::HostKernel(target)) = held;
                    let (reached, disposition) = self.advance_device(target)?;
                    if reached {
                        field.held_advance = None;
                        if matches!(held, HeldAdvance::Idle(_)) {
                            field.drain.rearm_idle();
                        }
                    }
                    disposition
                } else if lockstep && fn64_abi::controller_input_wait().is_some() {
                    self.resume_held_step_wait()?
                } else if vi_interrupts() != field.start_vi_interrupts {
                    break;
                } else if let Some(target) =
                    lockstep.then(fn64_abi::host_kernel_work_deadline).flatten()
                {
                    // `run_one_step` would commit this before resuming a guest.
                    // A wait there would put the digest on the other side of
                    // that guest step from a peer whose input was ready.
                    field.held_advance =
                        Some(HeldAdvance::HostKernel(target.max(fn64_abi::sim_time())));
                    continue;
                } else {
                    if !lockstep {
                        self.push_live_pads();
                    }
                    let next_priority = fn64_abi::next_runnable_priority();
                    let guest_thread_started = fn64_abi::has_started_guest_thread();
                    let stepped = field.drain.before_step(next_priority, guest_thread_started)
                        == DrainDecision::Step
                        && {
                            let _phase = fn64_abi::host_execution_phase(
                                fn64_audio::HostExecutionPhase::GuestStep,
                            );
                            fn64_abi::try_run_one_step()?
                        };
                    if !stepped {
                        let Some(deadline) = fn64_abi::next_device_deadline() else {
                            // The guest can stop the beam before going idle.
                            break;
                        };
                        field.held_advance =
                            Some(HeldAdvance::Idle(deadline.max(fn64_abi::sim_time())));
                        continue;
                    }
                    let priority = next_priority.expect("drain authorized a step without work");
                    field.drain.record_step(priority, guest_thread_started);
                    assert!(
                        field.drain.steps() < STEPS_PER_PUMP,
                        "fn64-shell: guest reached {STEPS_PER_PUMP} scheduling steps without a VI interrupt"
                    );
                    self.after_advance()?
                };
                if disposition == AdvanceDisposition::Stalled {
                    self.in_flight_field = Some(field);
                    return Ok(None);
                }
            }
            #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
            self.observe_play(false);
            self.publish_rumble();
            Ok(Some(field.drain.finish(fn64_abi::vi_swap_count())))
        }

        /// Push controller levels the window changed since the last step.
        fn push_live_pads(&mut self) {
            #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
            if self.recording.is_some() {
                return;
            }
            if self.play_script.is_some() {
                return;
            }
            for port in 0..4 {
                let mut state = self.pad_latch.load_port(port);
                if port == 0 {
                    state = merge_pad_and_mouse(state, self.field_mouse_input);
                }
                if state != (0, 0, 0) {
                    self.cancel_quick_launch();
                }
                if state != self.last_pushed_pads[port] {
                    self.last_pushed_pads[port] = state;
                    fn64_abi::set_controller_state(port, state.0, state.1, state.2);
                }
            }
        }

        fn publish_rumble(&self) {
            let rumble_mask = (0..4).fold(0u8, |mask, port| {
                mask | (u8::from(fn64_abi::rumble_active(port)) << port)
            });
            self.rumble_latch.store_mask(rumble_mask);
        }

        /// At most one VI edge per field. A wait may interrupt either the
        /// advance to that edge or the sub-field work it wakes.
        #[cfg(fn64_game_linked)]
        fn pump_edge_then_drain(&mut self) -> Result<Option<RetraceOutcome>, PumpError> {
            let mut field = self.in_flight_field.take().unwrap_or_else(|| {
                self.prepare_field_live_input();
                InFlightFieldPump {
                    drain: RetraceDrain::new(fn64_abi::vi_swap_count()),
                    start_interval: fn64_abi::vi_field_interval(),
                    start_vi_interrupts: fn64_abi::device_trace_summary().vi_interrupts,
                    retrace: fn64_abi::next_vi_deadline(),
                    held_advance: None,
                }
            });

            loop {
                if let Some(HeldAdvance::Idle(target) | HeldAdvance::HostKernel(target)) =
                    field.held_advance
                {
                    if self.advance_field_target(&mut field, target)? == AdvanceDisposition::Stalled
                    {
                        self.in_flight_field = Some(field);
                        return Ok(None);
                    }
                    continue;
                }
                if self.netplay.is_some() && fn64_abi::controller_input_wait().is_some() {
                    if self.resume_held_step_wait()? == AdvanceDisposition::Stalled {
                        self.in_flight_field = Some(field);
                        return Ok(None);
                    }
                    continue;
                }
                if let Some(tick) = field.retrace {
                    if self.advance_field_target(&mut field, tick)? == AdvanceDisposition::Stalled {
                        self.in_flight_field = Some(field);
                        return Ok(None);
                    }
                    continue;
                }

                // A guest woken by this edge may have disabled VI. Finish
                // the drain and let boot_step service the unpaced interval.
                let Some(next_vi) = fn64_abi::next_vi_deadline() else {
                    break;
                };
                let next_priority = fn64_abi::next_runnable_priority();
                let guest_thread_started = fn64_abi::has_started_guest_thread();
                if field
                    .drain
                    .before_step(next_priority, guest_thread_started)
                    == DrainDecision::Quiescent
                {
                    // Work awakened by VI can in turn schedule a sub-field
                    // device completion. Keep the next VI edge wall-paced.
                    if let Some(target) = subfield_device_deadline(
                        fn64_abi::sim_time(),
                        fn64_abi::next_device_deadline(),
                        next_vi,
                    ) {
                        if self.advance_field_target(&mut field, target)?
                            == AdvanceDisposition::Stalled
                        {
                            self.in_flight_field = Some(field);
                            return Ok(None);
                        }
                        continue;
                    }
                    // Exact closed loop: after retrace work blocks, the
                    // priority-0 idle thread calls pause_self, which makes it
                    // runnable again. The old driver treated every such yield
                    // as progress and resumed it 200,000 times on each of the
                    // two legitimate no-swap retraces at 20 fps.
                    // That consumed ~31 ms, halved VI delivery, and starved
                    // audio. One idle resume preserves its observable turn;
                    // seeing it again means no higher-priority guest work is
                    // runnable until the next external event/retrace.
                    break;
                }
                assert!(
                    field.drain.steps() < STEPS_PER_PUMP,
                    "fn64-shell: non-idle guest work exceeded {STEPS_PER_PUMP} scheduling steps in one retrace pump"
                );
                if self.netplay.is_none() {
                    self.push_live_pads();
                }

                let stepped = {
                    let _phase =
                        fn64_abi::host_execution_phase(fn64_audio::HostExecutionPhase::GuestStep);
                    fn64_abi::try_run_one_step()?
                };
                let priority = next_priority.expect("drain authorized a step without work");
                if stepped || fn64_abi::controller_input_wait().is_none() {
                    field.drain.record_step(priority, guest_thread_started);
                }
                if self.after_advance()? == AdvanceDisposition::Stalled {
                    self.in_flight_field = Some(field);
                    return Ok(None);
                }
                // A VI swap is an observation, not a scheduling boundary.
                // Returning here used to leave AudioMgr's same-retrace work
                // runnable. The next pump advanced VI first, so a new retrace
                // queued behind unfinished work. The guest coalesces
                // queued retraces, dropping one audio update per three after
                // its title path changes to one framebuffer swap per three
                // retraces. Drain this retrace to quiescence before time can
                // advance again; presentation still happens once below.
                if !stepped {
                    // Nothing is runnable and virtual time advances only at
                    // the top of the next pump, so retrying cannot make
                    // progress on this event-loop turn.
                    break;
                }
            }
            self.publish_rumble();
            // NOTE: the clock advance happens at the TOP of this fn, not here.
            // The old rule derived virtual time from WORK -- `tick += 100` per
            // idle iteration and again every 100 scheduling steps -- so its
            // rate tracked how hard the game was working, not the clock. Idle
            // early boot landed near 60 Hz by luck; once gameplay got busy
            // `steps % 100` fired far more often and the clock accelerated:
            // 59.9 Hz at swap 60 -> 122.1 Hz by swap 480, still climbing
            // (ROADMAP R5 probe 3). The audio thread produces one buffer per
            // retrace, so that over-produced ~2:1, pegged the ring at its cap,
            // and drop-oldest skipped playback = the static; the same
            // over-delivery advanced game logic too fast = the over-speed.
            Ok(Some(field.drain.finish(fn64_abi::vi_swap_count())))
        }

        #[cfg(fn64_game_linked)]
        fn advance_field_target(
            &mut self,
            field: &mut InFlightFieldPump,
            target: u64,
        ) -> Result<AdvanceDisposition, PumpError> {
            let (reached, disposition) = self.advance_device(target)?;
            field.held_advance = (!reached).then_some(HeldAdvance::Idle(target));
            if reached && field.retrace == Some(target) {
                field.retrace = None;
            }
            Ok(disposition)
        }

        fn invalidate_present_cache(&mut self) {
            if self.present_cache_mode.samples_dependencies() {
                self.present_cache.invalidate();
            }
        }

        fn drain_audio_underrun_trace(&mut self) {
            let dropped = fn64_abi::drain_audio_underrun_observations(
                &mut self.audio_underrun_observation_scratch,
            );
            self.record_audio_underrun_drain(dropped);
            let dropped = fn64_abi::drain_audio_buffer_observations(
                &mut self.audio_buffer_observation_scratch,
            );
            self.record_audio_buffer_drain(dropped);
        }

        fn drain_terminal_audio_trace(&mut self, probes: fn64_abi::TerminalAudioProbes) {
            let dropped = probes.host_execution.map_or(0, |probe| {
                probe.drain_underrun_observations(&mut self.audio_underrun_observation_scratch)
            });
            self.record_audio_underrun_drain(dropped);
            let dropped = probes.buffer.map_or(0, |probe| {
                probe.drain(&mut self.audio_buffer_observation_scratch)
            });
            self.record_audio_buffer_drain(dropped);
        }

        fn record_audio_underrun_drain(&mut self, dropped: u64) {
            if self.play_script.is_some() {
                self.play_script_field_audio_obs
                    .extend_from_slice(&self.audio_underrun_observation_scratch);
                self.play_script_field_audio_dropped =
                    self.play_script_field_audio_dropped.saturating_add(dropped);
            }
            self.audio_underrun_seq
                .record(&self.audio_underrun_observation_scratch, dropped);
            self.presentation_trace
                .record_audio_underruns(self.audio_underrun_observation_scratch.drain(..));
            self.presentation_trace.record_audio_underrun_loss(dropped);
        }

        fn record_audio_buffer_drain(&mut self, dropped: u64) {
            self.presentation_trace
                .record_audio_buffers(self.audio_buffer_observation_scratch.drain(..));
            self.presentation_trace.record_audio_buffer_loss(dropped);
        }

        fn drain_vi_scanout_trace(&mut self) {
            fn64_abi::drain_vi_scanout_observations(&mut self.vi_scanout_observation_scratch);
            self.presentation_trace
                .record_vi_scanouts(self.vi_scanout_observation_scratch.drain(..));
        }

        fn drain_render_trace(&mut self) {
            fn64_abi::drain_render_batch_observations(&mut self.render_observation_scratch);
            self.presentation_trace
                .record_render_batches(self.render_observation_scratch.drain(..));
            fn64_abi::drain_render_batch_dp_completion_observations(
                &mut self.render_dp_completion_observation_scratch,
            );
            self.presentation_trace.record_render_batch_dp_completions(
                self.render_dp_completion_observation_scratch.drain(..),
            );
            fn64_abi::drain_render_batch_dp_incomplete_observations(
                &mut self.render_dp_incomplete_observation_scratch,
            );
            self.presentation_trace.record_render_batch_dp_incomplete(
                self.render_dp_incomplete_observation_scratch.drain(..),
            );
            fn64_abi::drain_guest_task_observations(&mut self.guest_task_observation_scratch);
            self.presentation_trace
                .record_guest_tasks(self.guest_task_observation_scratch.drain(..));
        }

        fn probe_pump_present_dependency(
            &mut self,
        ) -> Option<framebuffer::PresentDependencyReceipt> {
            if !self.present_cache_mode.samples_dependencies() {
                return None;
            }
            let probe_started = std::time::Instant::now();
            let policy = framebuffer::PresentPolicy::from_video(&self.video);
            self.present_cache.synchronize_policy(policy);
            // The precedence ladder lives in `present_policy` (pure, tested);
            // this side keeps the register reads and the cache recording. The
            // shell-state half is asked FIRST so that, exactly as before, the
            // VI origin is not read at all when the overlay, the tripwire, a
            // frame dump, or a missing presenter already settles the answer --
            // this runs once per pump, on the frame path.
            let shell_facts = crate::present_policy::CacheabilityFacts {
                overlay_active: self.ui.overlay_active,
                frame_trip_armed: self.frame_trip.is_some(),
                frame_dump_armed: self.frame_dump_dir.is_some(),
                presenter_available: self.started,
            };
            let mut fb_offset = None;
            let uncacheable =
                crate::present_policy::shell_state_reason(shell_facts).or_else(|| {
                    // VI_ORIGIN, falling back to the swap pointer.
                    fb_offset = fn64_abi::scanout_vi_framebuffer()
                        .or_else(fn64_abi::current_vi_framebuffer)
                        .map(|offset| offset as usize);
                    crate::present_policy::framebuffer_reason(
                        crate::present_policy::FramebufferFacts {
                            framebuffer_offset: fb_offset,
                            rdram_len: self.rdram.bytes().len(),
                        },
                    )
                });
            let receipt = if let Some(reason) = uncacheable {
                self.present_cache.record_uncacheable_request(
                    self.present_cache_mode,
                    policy,
                    reason,
                )
            } else {
                // No reason means every check above passed, so the offset is
                // present, in range, and word-aligned.
                let fb_offset = fb_offset.expect("a cacheable frame has a framebuffer offset");
                let src_stride = fn64_abi::vi_width().map_or(FB_WIDTH, |w| w as usize);
                let target_width = crate::present_policy::presented_width(
                    src_stride,
                    self.video.overscan as usize,
                );
                let target_height = fn64_abi::vi_output_height().map_or(FB_HEIGHT, |height| {
                    crate::present_policy::presented_height(height as usize)
                });
                self.present_cache.probe(
                    self.present_cache_mode,
                    policy,
                    self.rdram.bytes(),
                    fb_offset,
                    src_stride,
                    target_width,
                    target_height,
                    fn64_abi::vi_blanked(),
                )
            };
            Some(receipt.with_probe_ns(
                u64::try_from(probe_started.elapsed().as_nanos()).unwrap_or(u64::MAX),
            ))
        }

        fn geometry_checkpoint(&self) -> GeometryCheckpoint {
            let playback = &self.geometry_playback;
            GeometryCheckpoint {
                read: self
                    .controller_replay
                    .as_ref()
                    .map_or(0, |r| r.reads(fn64_runtime::ControllerPort::ALL[0])),
                eligible: playback.eligible,
                enhanced: playback.enhanced,
                native: playback.native,
                held: playback.held,
                last_native_reason: playback.last_native_reason,
                stage_scale: self.staged_render_scale,
            }
        }

        fn geometry_heartbeat(
            &self,
            phase: &str,
            geometry: &GeometryCheckpoint,
            game_surface: bool,
            stage_sha256: Option<&str>,
        ) {
            // Read back by the window from the staged image it submitted.
            let stage_hash = stage_sha256.filter(|_| game_surface && self.pump_census.armed());
            let line = geometry_heartbeat_line(
                phase,
                geometry,
                self.geometry_submitted,
                self.distinct_geometry_submitted,
                self.ui.window_open && !self.ui.surface_occluded,
                self.ui.occlusion_epoch,
                stage_hash,
            );
            if phase == "final" {
                let (finished, overwrites) = self
                    .video
                    .geometry_control
                    .as_ref()
                    .map_or((0, 0), |control| {
                        (control.finished_images(), control.ready_overwrites())
                    });
                let counters = self.geometry_playback.final_counters(
                    finished,
                    overwrites,
                    self.distinct_geometry_submitted.iter().sum(),
                );
                println!("{line} {counters}");
            } else {
                println!("{line}");
            }
        }

        fn needs_every_presentation(&self) -> bool {
            self.frame_trip.is_some()
                || self.frame_dump_dir.is_some()
                || self.video_sync_probe.is_some()
                || self.av_sync_frame_dump_dir.is_some()
                || self.presentation_trace.is_enabled()
                || self.device_timing_trace.is_enabled()
        }

        fn pump_redraw_decision(
            &mut self,
        ) -> (Option<framebuffer::PresentDependencyReceipt>, bool) {
            let mode = self.present_cache_mode;
            if !mode.samples_dependencies() {
                return (None, false);
            }
            let ordinary = !self.ui.overlay_active && !self.needs_every_presentation();
            let policy = framebuffer::PresentPolicy::from_video(&self.video);
            self.present_cache.synchronize_policy(policy);
            let backend_match = fn64_abi::inspect_pending_vi_fields(|post_vi, source| {
                // A raw-RDRAM match cannot authorize skipping a backend output
                // (e.g. VI gamma dither can change with every retrace).
                if matches!(
                    source,
                    Some(fn64_abi::PresentedSourceFieldDelivery::Ready { .. })
                ) {
                    return Some(false);
                }
                if let Some(fn64_abi::PresentedPostViFieldDelivery::Ready {
                    field,
                    retrace_at,
                    ..
                }) = post_vi
                {
                    if self.video.effective_scale_factor() > 1 || self.staged_render_scale != 1 {
                        return Some(false);
                    }
                    let origin = field.presentation().scanout.registers().map(|r| r.origin());
                    if crate::widescreen::field_aspect(origin, *retrace_at)
                        != self.video.field_camera
                    {
                        return Some(false);
                    }
                    return Some(
                        ordinary
                            && self.worker_presentation
                            && self.present_cache.compare_post_vi(
                                field,
                                policy,
                                (self.fb_width, self.fb_height),
                                &self.rgba,
                                self.frame_seq,
                                mode,
                            ),
                    );
                }
                if post_vi.is_none() && source.is_none() {
                    return Some(false);
                }
                None
            });
            // The census keeps its raw framebuffer identity series for A/B
            // comparisons. Ordinary backend presentation needs no RDRAM walk.
            let mut receipt = if self.pump_census.armed() || backend_match.is_none() {
                self.probe_pump_present_dependency()
            } else {
                None
            };
            let exact_hit =
                ordinary && backend_match.unwrap_or_else(|| receipt.is_some_and(|r| r.exact_hit));
            let suppress = mode.suppresses_redraw(exact_hit);
            if let Some(r) = receipt.as_mut() {
                r.exact_hit = exact_hit;
                r.suppress_redraw = suppress;
            }
            (receipt, suppress)
        }

        /// Whether the picture last prepared is one colour, so black is too.
        #[cfg(not(fn64_game_linked))]
        fn picture_is_flat(&self) -> bool {
            // A picture that stayed on the GPU was never looked at.
            assert!(self.rgba_holds_a_frame, "no unpacked picture to judge");
            framebuffer::is_flat(&self.rgba)
        }

        /// Consume the ABI's newest presented field (or the owned frame) and
        /// prepare it for the window: the guest-side half of presentation.
        /// Runs on `fn64-emu`, so frame dumps, the frame tripwire and geometry
        /// selection observe every published field even while the window
        /// thread is stalled.
        fn prepare_frame(&mut self) -> Option<FramePayload> {
            let native_diagnostic = self.needs_every_presentation();
            let post_vi_delivery = fn64_abi::take_presented_post_vi_field();
            let source_delivery = fn64_abi::take_presented_source_field();
            let reuse_owned_rgba =
                post_vi_delivery.is_none() && source_delivery.is_none() && self.rgba_holds_a_frame;
            let reuse_resident_post_vi = post_vi_delivery.is_none()
                && source_delivery.is_none()
                && self.last_resident_post_vi.is_some();
            if post_vi_delivery.is_none()
                && source_delivery.is_none()
                && !reuse_owned_rgba
                && !reuse_resident_post_vi
            {
                return None;
            }
            let policy_before = framebuffer::PresentPolicy::from_video(&self.video);
            let mut presented_post_vi = None;
            let mut presented_source = None;
            let mut presentation_identity = None;
            if let Some(delivery) = post_vi_delivery {
                let stage = delivery.stage();
                let generation = delivery.generation();
                let retrace_at = delivery.retrace_at();
                if let Some(prior) = self.last_presented_post_vi_generation {
                    assert!(
                        generation > prior,
                        "presented post-VI generation {} did not advance past {}",
                        generation.get(),
                        prior.get(),
                    );
                }
                self.last_presented_post_vi_generation = Some(generation);
                if let fn64_abi::PresentedPostViFieldDelivery::Ready { field, .. } = delivery {
                    presentation_identity = Some((stage, generation.get(), retrace_at));
                    presented_post_vi = Some(field);
                }
            }
            if let Some(delivery) = source_delivery {
                let stage = delivery.stage();
                let generation = delivery.generation();
                let retrace_at = delivery.retrace_at();
                if let Some(prior) = self.last_presented_source_generation {
                    assert!(
                        generation > prior,
                        "presented source-field generation {} did not advance past {}",
                        generation.get(),
                        prior.get(),
                    );
                }
                self.last_presented_source_generation = Some(generation);
                if let fn64_abi::PresentedSourceFieldDelivery::Ready { field, .. } = delivery {
                    assert!(
                        presented_post_vi.is_none(),
                        "one retrace returned both source and post-VI host fields"
                    );
                    presentation_identity = Some((stage, generation.get(), retrace_at));
                    presented_source = Some(field);
                }
            }
            if let Some((_, _, retrace)) = presentation_identity {
                let origin = presented_post_vi
                    .as_ref()
                    .and_then(|field| field.presentation().scanout.registers().map(|r| r.origin()))
                    .or_else(|| presented_source.as_ref().map(|field| field.origin()));
                self.video.field_camera = crate::widescreen::field_aspect(origin, retrace);
            }
            let swap_count = fn64_abi::vi_swap_count();
            let heartbeat_due = self.reported_first_frame && self.heartbeat_cadence.due(swap_count);
            let play_wants_pin = self
                .play_script
                .as_ref()
                .is_some_and(|ps| ps.wants_pin_hash(ps.current_field_number()));
            let blank;
            let dependency;
            let mut resident_post_vi_fast: Option<fn64_render::PresentedPostViField> = None;
            if let Some(field) = presented_post_vi.as_ref() {
                let presentation = field.presentation();
                let src_width = field.width() as usize;
                let target_height = field.height() as usize;
                if src_width == 0 || target_height == 0 {
                    return None;
                }
                let vi_blanked = presentation.blanked
                    || matches!(
                        presentation.scanout.filters().pixel_type,
                        fn64_render::ViPixelType::Blank
                    );
                if !vi_blanked {
                    self.guest_source_size = crate::zoom_fill::logical_guest_source_size(field);
                }
                let target_width =
                    crate::present_policy::presented_width(src_width, self.video.overscan as usize);
                // `WindowField` crops right-edge overscan columns (`target_width`)
                // directly on the GPU in `copy_texture_to_texture` (and in
                // `copy_host` on fallback), so nonzero overscan no longer forces
                // a per-frame CPU readback on resident GPU post-VI fields.
                let needs_cpu_rgba = vi_blanked
                    || field.resident_image().is_none()
                    || native_diagnostic
                    || play_wants_pin
                    || self.frame_dump_dir.is_some()
                    || self.frame_trip.is_some()
                    || self.av_sync_frame_dump_dir.is_some()
                    || self.boot_art.is_some()
                    || !self.reported_first_frame
                    || heartbeat_due
                    || (presentation_identity.is_some() && self.presentation_trace.is_enabled())
                    || (presentation_identity.is_some()
                        && self
                            .video_sync_probe
                            .as_ref()
                            .is_some_and(|probe| probe.needs_hash()));
                if !needs_cpu_rgba {
                    self.fb_width = target_width;
                    self.fb_height = target_height;
                    self.rgba_holds_a_frame = false;
                    self.last_resident_post_vi = Some(field.share_native_field());
                    resident_post_vi_fast = Some(field.share_native_field());
                    blank = false;
                    dependency = None;
                } else {
                    framebuffer::ensure_cpu_rgba_storage(
                        &mut self.fb_width,
                        &mut self.fb_height,
                        &mut self.rgba,
                        target_width,
                        target_height,
                    );
                    framebuffer::copy_presented_post_vi_field(
                        field,
                        self.fb_width,
                        self.fb_height,
                        &mut self.rgba,
                    );
                    self.last_resident_post_vi = None;
                    self.rgba_holds_a_frame = true;
                    blank = vi_blanked || framebuffer::is_uniform(field.rgba8());
                    dependency = None;
                }
            } else if let Some(source) = presented_source.as_ref() {
                let presentation = source.presentation();
                let src_stride = source.stride_pixels() as usize;
                let target_height = source.height() as usize;
                let vi_blanked = presentation.blanked
                    || matches!(
                        presentation.scanout.filters().pixel_type,
                        fn64_render::ViPixelType::Blank
                    );
                let target_width = crate::present_policy::presented_width(
                    src_stride,
                    self.video.overscan as usize,
                );
                framebuffer::ensure_cpu_rgba_storage(
                    &mut self.fb_width,
                    &mut self.fb_height,
                    &mut self.rgba,
                    target_width,
                    target_height,
                );
                if !vi_blanked {
                    self.guest_source_size = (target_width as u32, target_height as u32);
                }
                framebuffer::copy_presented_source_field(
                    source,
                    self.fb_width,
                    self.fb_height,
                    &mut self.rgba,
                );
                self.last_resident_post_vi = None;
                self.rgba_holds_a_frame = true;
                blank = vi_blanked || framebuffer::is_uniform(source.rgba8());
                dependency = None;
            } else if reuse_resident_post_vi {
                let needs_cpu_rgba = native_diagnostic
                    || play_wants_pin
                    || self.frame_dump_dir.is_some()
                    || self.frame_trip.is_some()
                    || self.av_sync_frame_dump_dir.is_some()
                    || !self.reported_first_frame
                    || heartbeat_due;
                if needs_cpu_rgba {
                    let field = self
                        .last_resident_post_vi
                        .take()
                        .expect("reuse_resident_post_vi requires last_resident_post_vi");
                    let target_width = crate::present_policy::presented_width(
                        field.width() as usize,
                        self.video.overscan as usize,
                    );
                    let target_height = field.height() as usize;
                    framebuffer::ensure_cpu_rgba_storage(
                        &mut self.fb_width,
                        &mut self.fb_height,
                        &mut self.rgba,
                        target_width,
                        target_height,
                    );
                    framebuffer::copy_presented_post_vi_field(
                        &field,
                        self.fb_width,
                        self.fb_height,
                        &mut self.rgba,
                    );
                    self.rgba_holds_a_frame = true;
                    blank = framebuffer::is_uniform(field.rgba8());
                } else {
                    resident_post_vi_fast = self
                        .last_resident_post_vi
                        .as_ref()
                        .map(fn64_render::PresentedPostViField::share_native_field);
                    blank = false;
                }
                dependency = None;
            } else if reuse_owned_rgba {
                blank = framebuffer::is_uniform(&self.rgba);
                dependency = None;
            } else {
                // VI_ORIGIN, not the `osViSwapBuffer` bookkeeping pointer:
                // the two can differ by one measured 480-pixel row, and
                // only VI_ORIGIN is defined for a game that programs the
                // register directly. Fall back to the swap pointer only when
                // VI_ORIGIN has not been programmed at all.
                let fb_offset = match fn64_abi::scanout_vi_framebuffer()
                    .or_else(fn64_abi::current_vi_framebuffer)
                {
                    Some(o) => o as usize,
                    None => return None,
                };
                self.video.field_camera = crate::widescreen::field_aspect(
                    Some(fb_offset as u32),
                    fn64_abi::emulated_now(),
                );
                // The `^ 2` halfword decode assumes a word-aligned base.
                if fb_offset % 4 != 0 {
                    eprintln!(
                        "[fn64-shell] VI framebuffer at {fb_offset:#x} is not word-aligned -- \
                         skipping present (decode assumption violated)"
                    );
                    return None;
                }
                // The guest's own active output rectangle, from V_START.
                let target_height = fn64_abi::vi_output_height().map_or(FB_HEIGHT, |h| {
                    crate::present_policy::presented_height(h as usize)
                });
                let end = fb_offset + FB_BYTES;
                let rdram = self.rdram.bytes();
                let region: &[u8] = if end <= rdram.len() {
                    &rdram[fb_offset..end]
                } else if fb_offset < rdram.len() {
                    &rdram[fb_offset..]
                } else {
                    return None;
                };
                let vi_blanked = fn64_abi::vi_blanked();
                blank = vi_blanked || framebuffer::is_uniform(region);
                let src_stride = fn64_abi::vi_width().map_or(FB_WIDTH, |w| w as usize);
                // Overscan is a display POLICY (see video_config.rs); the
                // resize log reports the CLAMPED column count.
                let overscan = (self.video.overscan as usize).min(src_stride.saturating_sub(1));
                let target_width = crate::present_policy::presented_width(
                    src_stride,
                    self.video.overscan as usize,
                );
                if framebuffer::ensure_cpu_rgba_storage(
                    &mut self.fb_width,
                    &mut self.fb_height,
                    &mut self.rgba,
                    target_width,
                    target_height,
                ) {
                    println!(
                        "[fn64-shell] resized present surface to {target_width}x{target_height} \
                     (stride {src_stride} minus {overscan} overscan col(s) x active output \
                     lines); window shows the scanned-out rectangle less cropped overscan."
                    );
                }
                if !vi_blanked {
                    self.guest_source_size = (target_width as u32, target_height as u32);
                }
                dependency = self.present_cache_mode.samples_dependencies().then(|| {
                    framebuffer::PresentDependency::capture(
                        self.rdram.bytes(),
                        fb_offset,
                        src_stride,
                        self.fb_width,
                        self.fb_height,
                        vi_blanked,
                    )
                });
                if vi_blanked {
                    framebuffer::fill_opaque_black(&mut self.rgba);
                } else {
                    framebuffer::rgba5551_to_rgba8888(
                        fn64_runtime::RdramView::from_storage(self.rdram.bytes()),
                        fn64_runtime::RdramAddr::from_offset(fb_offset as u32),
                        src_stride,
                        self.fb_width,
                        self.fb_height,
                        &mut self.rgba,
                    );
                }
                self.last_resident_post_vi = None;
                self.rgba_holds_a_frame = true;
            }
            if let Some(rom) = crate::box_art::take_boot_request(
                &mut self.boot_art,
                !blank && self.rgba_holds_a_frame,
                &self.rgba,
            ) {
                let paths = self.effective_profile_paths.clone();
                let sha = self.identity.id().to_owned();
                let pixels = self.rgba.clone();
                let (width, height) = (self.fb_width as u32, self.fb_height as u32);
                if let Err(error) = std::thread::Builder::new()
                    .name("fn64-title-cover".into())
                    .spawn(move || {
                        if let Err(error) = crate::box_art::save_boot_title_fallback_for_rom(
                            &paths, &sha, &rom, &pixels, width, height,
                        ) {
                            eprintln!("[fn64-shell] cannot store title cover: {error}");
                        }
                    })
                {
                    eprintln!("[fn64-shell] cannot start title cover writer: {error}");
                }
            }
            let mut rgba_hash = resident_post_vi_fast
                .is_none()
                .then(|| framebuffer::PresentedRgbaHash::new(&self.rgba));
            // `--frame-dump <dir>` writes every prepared frame as a PNG at the
            // same recording point as the tripwire, so the two always agree
            // about frame numbering.
            if let Some(dir) = self.frame_dump_dir.as_ref() {
                let file = self.screenshotter.next_frame_dump_file_name(
                    rgba_hash
                        .as_mut()
                        .expect("frame dump requires host RGBA")
                        .exact(),
                );
                if let Err(e) = crate::screenshot::capture(
                    dir,
                    &file,
                    self.fb_width,
                    self.fb_height,
                    &self.rgba,
                    self.rgba_holds_a_frame,
                ) {
                    eprintln!("[fn64-shell] frame dump failed: {e}");
                }
            }
            if let Some(trip) = self.frame_trip.as_mut() {
                if self.frame_trip_verdict.is_none() {
                    match trip.observe(
                        rgba_hash
                            .as_mut()
                            .expect("frame tripwire requires host RGBA")
                            .exact(),
                    ) {
                        crate::frame_trip::Verdict::Pending => {}
                        settled => self.frame_trip_verdict = Some(settled),
                    }
                }
            }
            let requested = self.video.effective_scale_factor();
            // Source verified HLE motion provenance BEFORE the one-field HD
            // `GeometryPlayback` queue so we never stack a field of lag on top
            // of the one-frame interpolation window (§4).
            let motion_pair = if let (Some(ctrl), Some(field)) =
                (self.video.geometry_control.as_ref(), presented_post_vi.as_ref())
            {
                if ctrl.motion_capture_enabled() {
                    let samples = ctrl.latest_motion_samples();
                    (!samples.is_empty()).then(|| protocol::MotionPairToken {
                        scene_epoch: ctrl.scene_epoch(),
                        samples,
                        native_field: field.share_native_field(),
                    })
                } else {
                    None
                }
            } else {
                None
            };
            use crate::geometry_playback::FrameChoice;
            let selection = if requested > 1
                && !native_diagnostic
                && self.video.geometry_control.is_some()
                && (presented_post_vi.is_some() || reuse_owned_rgba || reuse_resident_post_vi)
            {
                let completed = presented_post_vi
                    .as_ref()
                    .and_then(|_| self.geometry_playback.due())
                    .and_then(|due| {
                        self.video
                            .geometry_control
                            .as_ref()?
                            .take_completed_for_within(due, std::time::Duration::from_millis(2))
                    });
                if let Some(control) = &self.video.geometry_control {
                    self.geometry_playback
                        .sync_raster_revision(control.raster_revision());
                }
                self.geometry_playback.select(
                    presented_post_vi.as_ref().map(|field| {
                        (field, self.last_presented_post_vi_generation.unwrap().get())
                    }),
                    completed,
                    requested,
                    self.video.overscan,
                    self.video.field_camera,
                    fn64_abi::vi_field_interval().unwrap_or(0),
                )
            } else if requested > 1 {
                self.geometry_playback.reset_preserving_coverage();
                if presented_post_vi.is_some() || (!reuse_owned_rgba && !reuse_resident_post_vi) {
                    let unique_id = presented_post_vi
                        .as_ref()
                        .map_or(swap_count, |field| field.presentation().noise_seed);
                    self.geometry_playback.record_suppressed_field(unique_id);
                }
                FrameChoice::Current
            } else {
                self.geometry_playback.reset();
                FrameChoice::Current
            };
            // A host hash can already have materialized this field. Keep its VI
            // provenance for the window even on those pumps.
            let mut current_field = resident_post_vi_fast.or_else(|| {
                let field = presented_post_vi.as_ref()?;
                field
                    .presentation()
                    .scanout
                    .registers()?
                    .resample()
                    .field
                    .interlaced()
                    .then(|| field.share_native_field())
            });
            let mut post_vi = |field, camera| {
                Stage::PostVi(self.field_history.prepare(
                    field,
                    self.fb_width as u32,
                    camera,
                    fn64_abi::vi_field_interval().unwrap_or(0),
                ))
            };
            let resolve_fallback = |playback: &crate::geometry_playback::GeometryPlayback,
                                    requested: u32,
                                    actual: u32,
                                    has_geometry_control: bool,
                                    native_diagnostic: bool| {
                use crate::stack::ScaleFallbackReason;
                if requested <= 1 || actual >= requested {
                    None
                } else if !has_geometry_control {
                    Some(ScaleFallbackReason::NonWgpuRenderer)
                } else if native_diagnostic {
                    Some(ScaleFallbackReason::DiagnosticMode)
                } else {
                    playback
                        .current_fallback()
                        .or_else(|| playback.last_native_reason.map(ScaleFallbackReason::Unavailable))
                        .or(Some(ScaleFallbackReason::Priming))
                }
            };
            let has_geometry_control = self.video.geometry_control.is_some();
            let play_field_num = self.play_script.as_ref().map(|ps| ps.current_field_number());
            let mut play_picture: Option<crate::play_script::PreparedPlayPicture> = None;
            let stage = match selection {
                FrameChoice::Buffered(field) => {
                    let mut pin_hd_hash: Option<String> = None;
                    if let Ok(image) = field.presentation_geometry() {
                        let inferred_ws = fn64_render_wgpu::PresentationWidescreenMode::infer_from_geometry_width(
                            field.width(),
                            image.scale(),
                            image.width(),
                        );
                        if crate::widescreen::profile_id().is_none() {
                            self.video.field_camera = match inferred_ws {
                                fn64_render_wgpu::PresentationWidescreenMode::Classic => {
                                    crate::video_config::CameraAspect::Original
                                }
                                fn64_render_wgpu::PresentationWidescreenMode::Wide16x9 => {
                                    crate::video_config::CameraAspect::Widescreen
                                }
                                fn64_render_wgpu::PresentationWidescreenMode::Ultra21x9 => {
                                    crate::video_config::CameraAspect::Ultrawide
                                }
                            };
                        }
                        let width = if inferred_ws.is_widened() {
                            image.width()
                        } else {
                            self.fb_width as u32 * image.scale()
                        };
                        if self.staged_render_scale != requested
                            && self.geometry_submitted[geometry_scale_slot(requested)] == 0
                        {
                            println!(
                                "[fn64-shell] presenting {requested}x GPU geometry at {width}x{}",
                                image.height()
                            );
                        }
                        if play_field_num.is_some() {
                            if play_wants_pin {
                                pin_hd_hash = image.try_rgba8().ok().map(|px| {
                                    crate::play_script::hash_rgba8(
                                        image.width(),
                                        image.height(),
                                        px,
                                    )
                                });
                            }
                            self.play_staged_hd_source = if let Some(res) = image.resident_image() {
                                Some(StagedHdPinSource::Resident {
                                    width: image.width(),
                                    height: image.height(),
                                    image: Arc::clone(res),
                                })
                            } else if let Some(digest) = pin_hd_hash.as_ref() {
                                Some(StagedHdPinSource::PreHashed(digest.clone()))
                            } else {
                                image.try_rgba8().ok().map(|px| {
                                    StagedHdPinSource::PreHashed(crate::play_script::hash_rgba8(
                                        image.width(),
                                        image.height(),
                                        px,
                                    ))
                                })
                            };
                        }
                        self.staged_render_scale = requested;
                        self.staged_scale_fallback = None;
                        self.staged_geometry_field = Some(field.share_native_field());
                    } else {
                        if crate::widescreen::profile_id().is_none() {
                            self.video.field_camera = crate::video_config::CameraAspect::Original;
                        }
                        self.staged_render_scale = 1;
                        self.staged_scale_fallback = resolve_fallback(
                            &self.geometry_playback,
                            requested,
                            1,
                            has_geometry_control,
                            native_diagnostic,
                        );
                        self.staged_geometry_field = None;
                        self.play_staged_hd_source = None;
                    }
                    if let Some(field_number) = play_field_num {
                        let (native_signature, resident_signature, pin_native_hash) =
                            if play_wants_pin || field.resident_image().is_none() {
                                if let Ok(px) = field.try_rgba8() {
                                    let h = crate::play_script::fnv1a_64_dimensioned(
                                        field.width(),
                                        field.height(),
                                        px,
                                    );
                                    (
                                        Some(((field.width(), field.height()), h)),
                                        None,
                                        play_wants_pin.then(|| format!("{h:016x}")),
                                    )
                                } else {
                                    let origin = field
                                        .presentation()
                                        .scanout
                                        .registers()
                                        .map_or(0, |r| r.origin());
                                    (None, Some((origin, field.width(), field.height(), swap_count)), None)
                                }
                            } else {
                                let origin = field
                                    .presentation()
                                    .scanout
                                    .registers()
                                    .map_or(0, |r| r.origin());
                                (None, Some((origin, field.width(), field.height(), swap_count)), None)
                            };
                        self.play_staged_native_sig = native_signature;
                        self.play_staged_resident_sig = resident_signature;
                        let pins = if play_wants_pin {
                            vec![crate::play_script::PinnedPictureHash {
                                field_number,
                                native_hash: pin_native_hash,
                                hd_hash: pin_hd_hash,
                            }]
                        } else {
                            Vec::new()
                        };
                        play_picture = Some(crate::play_script::PreparedPlayPicture {
                            native_signature,
                            resident_signature,
                            is_hd: self.staged_render_scale > 1,
                            is_widescreen: self.video.field_camera
                                != crate::video_config::CameraAspect::Original,
                            pins,
                        });
                    }
                    post_vi(field, self.video.field_camera)
                }
                FrameChoice::Current
                    if current_field.is_some()
                        && (!reuse_resident_post_vi || self.staged_render_scale != 1) =>
                {
                    if crate::widescreen::profile_id().is_none() {
                        self.video.field_camera = crate::video_config::CameraAspect::Original;
                    }
                    self.staged_render_scale = 1;
                    self.staged_scale_fallback = resolve_fallback(
                        &self.geometry_playback,
                        requested,
                        1,
                        has_geometry_control,
                        native_diagnostic,
                    );
                    self.staged_geometry_field = None;
                    self.play_staged_hd_source = None;
                    let field = current_field.take().expect("checked is_some above");
                    if let Some(field_number) = play_field_num {
                        let (native_signature, resident_signature, pin_native_hash) =
                            if play_wants_pin || field.resident_image().is_none() {
                                if let Ok(px) = field.try_rgba8() {
                                    let h = crate::play_script::fnv1a_64_dimensioned(
                                        field.width(),
                                        field.height(),
                                        px,
                                    );
                                    (
                                        Some(((field.width(), field.height()), h)),
                                        None,
                                        play_wants_pin.then(|| format!("{h:016x}")),
                                    )
                                } else {
                                    let origin = field
                                        .presentation()
                                        .scanout
                                        .registers()
                                        .map_or(0, |r| r.origin());
                                    (None, Some((origin, field.width(), field.height(), swap_count)), None)
                                }
                            } else {
                                let origin = field
                                    .presentation()
                                    .scanout
                                    .registers()
                                    .map_or(0, |r| r.origin());
                                (None, Some((origin, field.width(), field.height(), swap_count)), None)
                            };
                        self.play_staged_native_sig = native_signature;
                        self.play_staged_resident_sig = resident_signature;
                        let pins = if play_wants_pin {
                            vec![crate::play_script::PinnedPictureHash {
                                field_number,
                                native_hash: pin_native_hash,
                                hd_hash: None,
                            }]
                        } else {
                            Vec::new()
                        };
                        play_picture = Some(crate::play_script::PreparedPlayPicture {
                            native_signature,
                            resident_signature,
                            is_hd: false,
                            is_widescreen: self.video.field_camera
                                != crate::video_config::CameraAspect::Original,
                            pins,
                        });
                    }
                    post_vi(field, self.video.field_camera)
                }
                FrameChoice::Current
                    if current_field.is_none()
                        && (!reuse_owned_rgba || self.staged_render_scale != 1) =>
                {
                    if crate::widescreen::profile_id().is_none() {
                        self.video.field_camera = crate::video_config::CameraAspect::Original;
                    }
                    self.staged_render_scale = 1;
                    self.staged_scale_fallback = resolve_fallback(
                        &self.geometry_playback,
                        requested,
                        1,
                        has_geometry_control,
                        native_diagnostic,
                    );
                    self.staged_geometry_field = None;
                    self.play_staged_hd_source = None;
                    #[cfg(feature = "field-costs")]
                    let _cost = fn64_runtime::field_costs::picture(
                        fn64_runtime::field_costs::Picture::Stage,
                    );
                    self.field_history = Default::default();
                    let width = self.fb_width as u32;
                    let height = self.fb_height as u32;
                    if let Some(field_number) = play_field_num {
                        let h = crate::play_script::fnv1a_64_dimensioned(width, height, &self.rgba);
                        let native_signature = Some(((width, height), h));
                        self.play_staged_native_sig = native_signature;
                        self.play_staged_resident_sig = None;
                        let pins = if play_wants_pin {
                            vec![crate::play_script::PinnedPictureHash {
                                field_number,
                                native_hash: Some(format!("{h:016x}")),
                                hd_hash: None,
                            }]
                        } else {
                            Vec::new()
                        };
                        play_picture = Some(crate::play_script::PreparedPlayPicture {
                            native_signature,
                            resident_signature: None,
                            is_hd: false,
                            is_widescreen: self.video.field_camera
                                != crate::video_config::CameraAspect::Original,
                            pins,
                        });
                    }
                    Stage::Native {
                        rgba: self.rgba.clone(),
                        width,
                        height,
                    }
                }
                FrameChoice::Hold | FrameChoice::Current => {
                    self.staged_scale_fallback = resolve_fallback(
                        &self.geometry_playback,
                        requested,
                        self.staged_render_scale,
                        has_geometry_control,
                        native_diagnostic,
                    );
                    if let Some(field_number) = play_field_num {
                        let is_hd = self.staged_render_scale > 1;
                        let pins = if play_wants_pin {
                            let pin_native_hash = if self.rgba_holds_a_frame {
                                Some(crate::play_script::hash_rgba8(
                                    self.fb_width as u32,
                                    self.fb_height as u32,
                                    &self.rgba,
                                ))
                            } else {
                                self.last_resident_post_vi.as_ref().and_then(|field| {
                                    field.try_rgba8().ok().map(|px| {
                                        crate::play_script::hash_rgba8(
                                            field.width(),
                                            field.height(),
                                            px,
                                        )
                                    })
                                })
                            };
                            let pin_hd_hash = is_hd
                                .then(|| {
                                    self.play_staged_hd_source
                                        .as_ref()
                                        .and_then(StagedHdPinSource::hash)
                                })
                                .flatten();
                            vec![crate::play_script::PinnedPictureHash {
                                field_number,
                                native_hash: pin_native_hash,
                                hd_hash: pin_hd_hash,
                            }]
                        } else {
                            Vec::new()
                        };
                        play_picture = Some(crate::play_script::PreparedPlayPicture {
                            native_signature: self.play_staged_native_sig,
                            resident_signature: self.play_staged_resident_sig,
                            is_hd,
                            is_widescreen: self.video.field_camera
                                != crate::video_config::CameraAspect::Original,
                            pins,
                        });
                    }
                    Stage::Keep
                }
            };
            // The identity consumers of a successful submission, decided now:
            // the window reports success later, and only this thread holds
            // the bytes. Ordinary fields still skip the serial FNV pass.
            let hash_required = (presentation_identity.is_some()
                && self.presentation_trace.is_enabled())
                || (presentation_identity.is_some()
                    && self
                        .video_sync_probe
                        .as_ref()
                        .is_some_and(|probe| probe.needs_hash()))
                || (!self.reported_first_frame && !blank)
                || heartbeat_due;
            let exact_rgba_hash = hash_required.then(|| {
                rgba_hash
                    .as_mut()
                    .expect("hash-requiring frame must materialize host RGBA")
                    .exact()
            });
            drop(rgba_hash);
            self.frame_seq += 1;
            let seq = self.frame_seq;
            let timing_sample = self.hud_timing.sample(std::time::Instant::now());
            let hud_line = self
                .video
                .hud_visible()
                .then(|| timing_sample.map(|sample| sample.line()))
                .flatten();
            let picture_at = if matches!(stage, Stage::Keep) {
                self.last_presented.as_ref().and_then(|r| r.picture_at)
            } else {
                self.perf.completed_at()
            };
            #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
            let picture_at = match self.recording.as_mut() {
                Some(r) => r.picture_at(presented_post_vi.as_ref(), self.perf.completed_at(), &stage),
                None => picture_at,
            };
            let record = PreparedRecord {
                picture_at,
                seq,
                presentation_identity,
                swap_count,
                width: self.fb_width,
                height: self.fb_height,
                blank,
                exact_rgba_hash,
                dependency,
                presented_post_vi: presented_post_vi.is_some(),
                staged_render_scale: self.staged_render_scale,
                staged_geometry_field: self
                    .staged_geometry_field
                    .as_ref()
                    .map(fn64_render::PresentedPostViField::share_native_field),
                play_picture,
                requested,
                native_diagnostic,
                checkpoint: heartbeat_due.then(|| GuestCheckpoint {
                    swap: swap_count,
                    geometry: self.geometry_checkpoint(),
                    audio: AudioCheckpoint::sample(),
                }),
                policy_before,
                present_cache_generation: self.present_cache.generation(),
                census_origin: self.pump_census.present_origin(),
            };
            let debug_telemetry = self.build_debug_telemetry();
            let visualizer_state = self
                .video
                .input_overlay_visible()
                .then(|| self.sample_visualizer_state());
            Some(FramePayload {
                seq,
                stage,
                field_camera: self.video.field_camera,
                staged_render_scale: self.staged_render_scale,
                native_source_size: self.guest_source_size,
                motion_pair,
                hd_coverage: (requested > 1).then(|| self.geometry_playback.coverage()),
                scale_fallback: self.staged_scale_fallback,
                timing_sample,
                hud_line,
                heartbeat_due,
                record,
                debug_telemetry,
                visualizer_state,
            })
        }

        /// Sample the guest-consumed N64 controller input for the active port
        /// on `fn64-emu` (authoritative SI poll under netplay/replays, or the
        /// last pushed local pad state) together with that port's Rumble Pak bit.
        fn sample_visualizer_state(&self) -> fn64_ui::ControllerVisualizerState {
            let port = self
                .netplay
                .as_ref()
                .and_then(|netplay| netplay.local_ports().iter().next())
                .unwrap_or(fn64_runtime::ControllerPort::PORT_1);
            let (buttons, stick_x, stick_y) = fn64_abi::last_committed_controller_poll()
                .and_then(|poll| poll.bundle.input(port))
                .or_else(|| {
                    self.controller_replay
                        .as_ref()
                        .and_then(|replay| replay.last_read(port))
                })
                .map(|pad| (pad.button, pad.stick_x, pad.stick_y))
                .unwrap_or_else(|| self.last_pushed_pads[port.index()]);
            let rumble_active = fn64_abi::rumble_active(port.index());
            fn64_ui::ControllerVisualizerState::from_raw(buttons, stick_x, stick_y)
                .with_port((port.index() + 1) as u8)
                .with_rumble(rumble_active)
        }

        fn publish_frame(&mut self, endpoint: &Endpoint) {
            #[cfg(feature = "field-costs")]
            let capture = self
                .pump_census
                .present_origin()
                .filter(|_| crate::pump_census::collect_field_costs())
                .map(|index| {
                    (
                        index,
                        crate::pump_census::field_costs::Capture::start(
                            fn64_runtime::field_costs::Picture::Prepare,
                        ),
                    )
                });
            #[cfg(feature = "field-costs")]
            let finish = |app: &mut Self| {
                if let Some((index, capture)) = capture {
                    app.pump_census.costs.prepared(index, capture.finish());
                }
            };
            let Some(payload) = self.prepare_frame() else {
                #[cfg(feature = "field-costs")]
                finish(self);
                return;
            };
            #[cfg(feature = "field-costs")]
            finish(self);
            let replaced = endpoint.publish_frame_merging(payload, |older, mut newer| {
                // A Keep frame means "what the presenter already holds"; when
                // the window never took the frame it depended on, carry that
                // frame's stage forward instead.
                if matches!(newer.stage, Stage::Keep) {
                    newer.record.picture_at = older.record.picture_at;
                    newer.stage = older.stage;
                    newer.record.carry_play_picture_from(&older.record);
                }
                newer
            });
            self.perf.mailbox_replacements += u64::from(replaced);
        }

        /// The window's account of one attempt: the host-side half of what
        /// `present` used to do inline, joined to the record of the field the
        /// attempt showed.
        fn on_present_report(&mut self, report: PresentReport) {
            let fresh_submission = report.record.is_some();
            let record = match report.record {
                Some(record) => {
                    assert_eq!(record.seq, report.seq, "present report names another frame");
                    self.last_presented = Some(record.repeat());
                    self.last_reported_seq = self.last_reported_seq.max(record.seq);
                    record
                }
                None => match &self.last_presented {
                    Some(record) if record.seq == report.seq => record.repeat(),
                    _ => panic!(
                        "window re-presented frame {} without a fresh presentation of it",
                        report.seq
                    ),
                },
            };
            #[cfg(feature = "field-costs")]
            if let (Some(index), Some(costs)) = (record.census_origin, report.costs) {
                self.pump_census.costs.presented(index, *costs);
            }
            let present_wall = report.ended.saturating_duration_since(report.started);
            // An OS redraw of already staged content has no preparing pump;
            // it counts toward the interval it was reported in.
            let census_origin = record
                .census_origin
                .or_else(|| self.pump_census.present_origin());
            let before_reconfigure = match report.result {
                PresentResult::Submitted { before_reconfigure } => before_reconfigure,
                PresentResult::Skipped | PresentResult::Failed => {
                    if self.present_cache_mode.samples_dependencies() {
                        if report.result == PresentResult::Failed {
                            self.present_cache.record_failure();
                        } else {
                            self.present_cache.record_skipped();
                        }
                    }
                    self.present_times.record(present_wall);
                    self.pump_census
                        .record_window_present(census_origin, present_wall);
                    self.drain_vi_scanout_trace();
                    self.presentation_trace.record_window_present_span(
                        record.presentation_identity,
                        report.started,
                        report.ended,
                        false,
                    );
                    self.drain_audio_underrun_trace();
                    return;
                }
            };
            let presented_at = report.ended;
            self.perf.submitted(presented_at, record.picture_at);
            let game_surface = !report.overlay_open_before && !report.overlay_active_after;
            if game_surface && fresh_submission {
                if let Some(ps) = self.play_script.as_mut() {
                    ps.note_submitted_present(record.play_picture.as_ref());
                }
            }
            #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
            if game_surface {
                self.play_submitted(record.picture_at);
            }
            if game_surface {
                self.geometry_playback.submitted(record.staged_render_scale);
            }
            if record.staged_render_scale > 1 && game_surface {
                let index = geometry_scale_slot(record.staged_render_scale);
                self.geometry_submitted[index] += 1;
                let staged = record
                    .staged_geometry_field
                    .as_ref()
                    .expect("enhanced submission has a native field");
                if self
                    .last_geometry_submission
                    .as_ref()
                    .is_none_or(|(scale, field)| {
                        *scale != record.staged_render_scale || !field.same_native_field(staged)
                    })
                {
                    self.distinct_geometry_submitted[index] += 1;
                    self.last_geometry_submission =
                        Some((record.staged_render_scale, staged.share_native_field()));
                }
            }
            self.drain_render_trace();
            self.drain_vi_scanout_trace();
            self.presentation_trace.record_window_present_span(
                record.presentation_identity,
                report.started,
                presented_at,
                true,
            );
            self.drain_audio_underrun_trace();
            self.presentation_trace
                .observe_audio(fn64_abi::audio_presentation_state(), presented_at);
            self.presentation_trace
                .observe_audio_stream_start(fn64_abi::audio_stream_start_landmark());
            if let Some((stage, presentation_generation, retrace_at)) = record.presentation_identity
            {
                if self.presentation_trace.is_enabled() {
                    self.presentation_trace.record_vi_present(
                        stage,
                        presentation_generation,
                        retrace_at,
                        record.swap_count,
                        record
                            .exact_rgba_hash
                            .expect("enabled presentation trace requires RGBA identity"),
                        record.width,
                        record.height,
                        presented_at,
                    );
                }
            }
            if let (Some(probe), Some((stage, presentation_generation, retrace_at))) =
                (self.video_sync_probe.as_mut(), record.presentation_identity)
            {
                let landmark = probe.needs_hash().then(|| {
                    probe.observe_successful_present(
                        record
                            .exact_rgba_hash
                            .expect("armed video-sync probe requires RGBA identity"),
                        stage,
                        presentation_generation,
                        record.swap_count,
                        retrace_at,
                        presented_at,
                    )
                });
                if let Some(Some(landmark)) = landmark {
                    eprintln!(
                        "[fn64-av-sync] video hash={:016x} occurrence={} stage={} \
                         presentation_generation={} swap={} \
                         retrace_cycle={} presented=success",
                        landmark.rgba_hash,
                        landmark.occurrence,
                        landmark.stage.serialized_name(),
                        landmark.presentation_generation,
                        landmark.swap_count,
                        landmark.retrace_at.get(),
                    );
                    self.presentation_trace.record_video_cue(landmark);
                    self.video_sync_landmark = Some(landmark);
                }
            }
            let prepared = framebuffer::PreparedPresent {
                seq: record.seq,
                generation: record.present_cache_generation,
            };
            if (record.requested > 1 && !record.native_diagnostic) || before_reconfigure {
                if self.present_cache_mode.samples_dependencies() {
                    self.present_cache.record_uncacheable_submission();
                }
            } else if record.presented_post_vi
                && game_surface
                && self.present_cache_mode.samples_dependencies()
            {
                self.present_cache.record_reported_post_vi_submission(
                    record.policy_before,
                    prepared,
                    self.frame_seq,
                );
            } else if let Some(dependency) = record.dependency {
                self.present_cache
                    .record_reported_success(dependency, prepared, self.frame_seq);
                // An overlay toggle during this submission still showed the
                // old composition: install it first, then invalidate the
                // generation the next pump consumes.
                if report.overlay_open_before != report.overlay_open_after {
                    self.present_cache.invalidate();
                }
                self.present_cache.synchronize_policy(record.policy_before);
                self.present_cache
                    .synchronize_policy(framebuffer::PresentPolicy::from_video(&self.video));
            }
            self.present_times.record(present_wall);
            self.pump_census
                .record_window_present(census_origin, present_wall);

            if !self.reported_first_frame {
                let swaps = record.swap_count;
                if record.blank {
                    println!(
                        "[fn64-shell] presenting VI framebuffer (swap #{swaps}) -- currently \
                         BLANK/uniform (game hasn't rendered visible geometry yet; the projection \
                         path may still be landing). Window + present path are live."
                    );
                    self.reported_first_frame = true;
                } else if let Some(rgba_hash) = record.exact_rgba_hash {
                    println!(
                        "[fn64-shell] presenting VI framebuffer (swap #{swaps}) -- non-uniform, \
                         rgba_hash={rgba_hash:016x} (hash is a comparison key, not a correctness \
                         claim); vi_width={} (framebuffer line stride, presented at {FB_WIDTH}).",
                        fn64_abi::vi_width()
                            .map_or_else(|| format!("unset->{FB_WIDTH}"), |w| w.to_string())
                    );
                    self.reported_first_frame = true;
                }
            } else if let Some(checkpoint) = self.heartbeat_cadence.take(record.checkpoint) {
                self.geometry_heartbeat(
                    "heartbeat",
                    &checkpoint.geometry,
                    game_surface,
                    report.stage_sha256.as_deref(),
                );
                let rgba_hash = record
                    .exact_rgba_hash
                    .expect("presentation heartbeat requires RGBA identity");
                self.print_present_heartbeat(&checkpoint, record.blank, rgba_hash);
            }
        }

        fn print_present_heartbeat(
            &mut self,
            checkpoint: &GuestCheckpoint,
            blank: bool,
            rgba_hash: u64,
        ) {
            let swaps = checkpoint.swap;
            let state = if blank { "uniform" } else { "non-uniform" };
            // Audio counters in the same line: shows at a glance whether the
            // game is producing PCM (ai_buffers/nonzero) and whether it
            // reaches the backend (backend_buffers).
            let audio = checkpoint.audio.output;
            // R5 probe 3 on the same line as ring_frames, deliberately: this
            // pairing IS the experiment (retrace_hz above the mode's rate
            // would explain both pegged-ring static and over-speed).
            let cadence = match checkpoint.audio.retrace_hz {
                Some(hz) => format!("{hz:.1}"),
                None => "n/a".to_string(),
            };
            let interval = self
                .frame_intervals
                .take_stats()
                .expect("heartbeat must follow at least one pump interval");
            let pump = self
                .pump_times
                .take_stats()
                .expect("heartbeat must follow at least one pump");
            let present = self
                .present_times
                .take_stats()
                .expect("heartbeat must follow at least one present");
            let window_hz = 1000.0 / interval.median_ms;
            // `over_budget` is the fraction of pumps whose OWN COST breached
            // the deadline -- not of frame intervals, whose median sits on
            // FRAME and made the old count a coin flip on scheduler jitter.
            let over_budget = self.pumps_over_budget;
            let over_budget_pct = if interval.samples > 0 {
                100.0 * over_budget as f64 / interval.samples as f64
            } else {
                0.0
            };
            self.pumps_over_budget = 0;
            let average_steps = self.pump_steps_total as f64 / self.pump_step_samples.max(1) as f64;
            let audio_health = checkpoint.audio.health;
            let audio_rates = checkpoint.audio.rates;
            let (
                audio_callbacks,
                audio_underrun_sample_slots,
                window_underrun_sample_slots,
                audio_contention_sample_slots,
                window_contention_sample_slots,
                audio_dropped_sample_slots,
                audio_late_callbacks,
                window_late_callbacks,
                max_callback_gap_us,
            ) = audio_health
                .map(|health| {
                    (
                        health.callbacks,
                        health.underrun_sample_slots.get(),
                        health
                            .underrun_sample_slots
                            .get()
                            .saturating_sub(self.last_audio_underrun_sample_slots),
                        health.contention_sample_slots.get(),
                        health
                            .contention_sample_slots
                            .get()
                            .saturating_sub(self.last_audio_contention_sample_slots),
                        health.dropped_sample_slots.get(),
                        health.late_callbacks,
                        health
                            .late_callbacks
                            .saturating_sub(self.last_audio_late_callbacks),
                        health.max_callback_gap_us,
                    )
                })
                .unwrap_or((0, 0, 0, 0, 0, 0, 0, 0, 0));
            let audio_non_contention_silence_slots =
                audio_underrun_sample_slots.saturating_sub(audio_contention_sample_slots);
            let (ai_status_reads, ai_busy_returns) = checkpoint.audio.ai_status;
            let (ai_length_reads, ai_length_last) = checkpoint.audio.ai_length;
            let present_cache = self.present_cache.stats();
            let vi_join_skips = checkpoint.audio.vi_join_skips;
            let (rdp_deadline_waits, rdp_deadline_ns) = checkpoint.audio.rdp_deadline;
            println!(
                "[fn64-shell] present heartbeat: VI swap #{swaps} ({state}, \
                 rgba_hash={rgba_hash:016x}; visual correctness not inferred); \
                 retrace_hz={cadence} cumulative, window_hz={window_hz:.1}; \
                 timing_ms median/p95/p99/max: interval={:.2}/{:.2}/{:.2}/{:.2} \
                 pump={:.2}/{:.2}/{:.2}/{:.2} present={:.2}/{:.2}/{:.2}/{:.2} (n={}); \
                 over_budget={over_budget}/{} ({over_budget_pct:.1}% of pumps > 16.67ms); \
                 pump_steps avg/max={average_steps:.1}/{}; audio: \
                 ai_buffers={} samples={} nonzero={} backend_buffers={} ring_frames={:?} \
                 callbacks={audio_callbacks} underrun_sample_slots={audio_underrun_sample_slots} \
                 (+{window_underrun_sample_slots} window; non_contention={audio_non_contention_silence_slots} \
                 contention={audio_contention_sample_slots} +{window_contention_sample_slots} window) \
                 dropped_sample_slots={audio_dropped_sample_slots} \
                 late_callbacks={audio_late_callbacks} \
                 (+{window_late_callbacks} window) max_callback_gap_us={max_callback_gap_us} \
                 ai_status_reads/busy={ai_status_reads}/{ai_busy_returns} \
                 ai_length_reads/last={ai_length_reads}/{ai_length_last} \
                 vi_join_skips={vi_join_skips} \
                 rdp_deadline_waits={rdp_deadline_waits} rdp_deadline_ns={rdp_deadline_ns} \
                 guest/stream_hz={audio_rates:?}; present_cache: mode={} \
                 requests={} hits={} misses={} successful_presents={} failed_presents={} \
                 invalidations={} dependency_samples={} dependency_bytes={} \
                 logical_digest={:016x}",
                interval.median_ms,
                interval.p95_ms,
                interval.p99_ms,
                interval.max_ms,
                pump.median_ms,
                pump.p95_ms,
                pump.p99_ms,
                pump.max_ms,
                present.median_ms,
                present.p95_ms,
                present.p99_ms,
                present.max_ms,
                interval.samples,
                interval.samples,
                self.pump_steps_max,
                audio.ai_buffers,
                audio.samples,
                audio.nonzero_samples,
                audio.backend_buffers,
                checkpoint.audio.ring_frames,
                self.present_cache_mode.name(),
                present_cache.requests,
                present_cache.hits,
                present_cache.misses,
                present_cache.successful_presents,
                present_cache.failed_presents,
                present_cache.invalidations,
                present_cache.dependency_samples,
                present_cache.dependency_bytes,
                present_cache.logical_digest,
            );
            self.pump_steps_total = 0;
            self.pump_steps_max = 0;
            self.pump_step_samples = 0;
            self.last_audio_underrun_sample_slots = audio_underrun_sample_slots;
            self.last_audio_contention_sample_slots = audio_contention_sample_slots;
            self.last_audio_late_callbacks = audio_late_callbacks;
        }

        /// Act on a settled frame-tripwire verdict. On `fn64-emu` this is
        /// ordinary Rust: the old extern "C" redraw-callback hazard is gone,
        /// but the run still ends through the one teardown path.
        fn settle_frame_trip(&mut self) -> Flow {
            let Some(verdict) = self.frame_trip_verdict.take() else {
                return Flow::Continue;
            };
            use crate::frame_trip::Verdict;
            use crate::trip_report::{self, Stream};
            let path = self
                .frame_trip
                .as_ref()
                .map(|t| t.path().display().to_string())
                .unwrap_or_default();
            let report = match verdict {
                Verdict::Recorded(n) => {
                    let write_error = self
                        .frame_trip
                        .as_ref()
                        .expect("verdict implies trip")
                        .write()
                        .err()
                        .map(|e| e.to_string());
                    trip_report::report_recorded(n, &path, write_error.as_deref())
                }
                settled => trip_report::report(&settled, &path),
            };
            match report.stream {
                Stream::Stdout => println!("{}", report.message),
                Stream::Stderr => eprintln!("{}", report.message),
            }
            use std::io::Write as _;
            let _ = std::io::stdout().flush();
            let _ = std::io::stderr().flush();
            self.exit_code = Some(report.code);
            self.exit_path = "frame-trip-verdict";
            Flow::Exit
        }

        /// Before programming VI, boot can only pace against guest work and
        /// exact device deadlines.
        fn boot_step(&mut self) -> Result<AdvanceDisposition, PumpError> {
            #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
            self.begin_play_pump();
            if let Some(target) = self.boot_held_advance {
                let (reached, disposition) = self.advance_device(target)?;
                self.boot_held_advance = (!reached).then_some(target);
                return Ok(disposition);
            }
            if self.netplay.is_some() && fn64_abi::controller_input_wait().is_some() {
                return self.resume_held_step_wait();
            }
            #[cfg(not(fn64_game_linked))]
            if let Some(target) = self
                .netplay
                .is_some()
                .then(fn64_abi::host_kernel_work_deadline)
                .flatten()
            {
                self.boot_held_advance = Some(target.max(fn64_abi::sim_time()));
                return Ok(AdvanceDisposition::Ready);
            }
            let stepped = {
                let _phase =
                    fn64_abi::host_execution_phase(fn64_audio::HostExecutionPhase::GuestStep);
                fn64_abi::try_run_one_step()?
            };
            let disposition = self.after_advance()?;
            #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
            self.observe_play(false);
            if stepped || disposition == AdvanceDisposition::Stalled {
                return Ok(disposition);
            }
            let current = fn64_abi::sim_time();
            let Some(next) = fn64_abi::next_device_deadline() else {
                return Ok(AdvanceDisposition::Ready);
            };
            assert!(
                next >= current,
                "pre-VI device deadline regressed from {current} to {next}"
            );
            let (reached, disposition) = self.advance_device(next)?;
            #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
            self.observe_play(false);
            self.boot_held_advance = (!reached).then_some(next);
            Ok(disposition)
        }

        fn exit_netplay(&mut self, error: NetplayError) -> Flow {
            crate::runtime_log::error("netplay", format!("netplay_session_failed error={error}"));
            eprintln!("[fn64-netplay] session failed: {error}");
            if let Some(netplay) = &mut self.netplay {
                netplay.shutdown(error.disconnect_reason());
            }
            self.exit_path = "netplay-error";
            self.exit_code = Some(1);
            Flow::Exit
        }

        fn exit_guest_crash(&mut self, report: fn64_abi::GuestCrashReport) -> Flow {
            crate::runtime_log::error("game", format!("guest_crash {report}"));
            eprintln!("[fn64-shell] guest stopped: {report}");
            if let Some(netplay) = &mut self.netplay {
                netplay.shutdown(DisconnectReason::ProtocolError);
            }
            self.guest_crash = Some(report);
            self.exit_path = "guest-crash";
            self.exit_code = Some(1);
            Flow::Exit
        }

        fn exit_pump_error(&mut self, error: PumpError) -> Flow {
            match error {
                PumpError::Netplay(error) => self.exit_netplay(error),
                PumpError::GuestCrash(report) => self.exit_guest_crash(report),
            }
        }

        fn resume_netplay_clock(&mut self, now: std::time::Instant) {
            if std::mem::take(&mut self.netplay_was_stalled) {
                // Only re-anchor an already-established VI wall epoch; before
                // VI is programmed, `schedule()` owns creating the epoch on
                // the first paced field.
                if let Some(clock) = &mut self.emulated_wall_clock {
                    *clock = crate::timing::EmulatedWallClock::new(fn64_abi::emulated_now(), now);
                }
            }
        }

        fn fast_forward_block(&self) -> FastForwardBlockReason {
            if self.netplay.is_some() {
                FastForwardBlockReason::Netplay
            } else if {
                #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
                let rec = self.recording.is_some();
                #[cfg(any(not(feature = "play-recording"), fn64_game_linked))]
                let rec = false;
                rec || self
                    .flight_recorder
                    .as_ref()
                    .is_some_and(|fr| fr.is_recording())
            } {
                FastForwardBlockReason::Recording
            } else if self.capture_mode
                || self.pump_census.armed()
                || self.needs_every_presentation()
                || self.controller_replay.is_some()
                || self.play_script.is_some()
            {
                FastForwardBlockReason::Diagnostics
            } else {
                FastForwardBlockReason::Eligible
            }
        }

        fn cancel_quick_launch(&mut self) {
            #[cfg(not(fn64_game_linked))]
            self.quick_launch.cancel();
        }

        fn sync_fast_forward(&mut self, now: std::time::Instant) -> bool {
            self.mouse_latch
                .set_accepts_live_input(self.live_mouse_input_allowed());
            let block = self.fast_forward_block();
            if block != FastForwardBlockReason::Eligible {
                self.cancel_quick_launch();
            }
            self.fast_forward_latch.set_block_reason(block);
            let want = self.fast_forward_latch.is_requested_and_eligible();
            #[cfg(not(fn64_game_linked))]
            let want = want || self.quick_launch.warping();
            if want != self.fast_forward_active {
                self.fast_forward_active = want;
                self.fast_forward_latch.set_active(want);
                if want {
                    if let Some(controls) = &self.audio_controls {
                        controls.set_stall_gain(0.0);
                    }
                    if let Some(ff_audio) = &self.fast_forward_audio {
                        ff_audio.set_active(true);
                    }
                    self.fast_forward_present_gate.reset();
                } else {
                    if let Some(clock) = &mut self.emulated_wall_clock {
                        clock.reanchor(fn64_abi::emulated_now(), now);
                    }
                    self.last_pump_started = None;
                    if let Some(ff_audio) = &self.fast_forward_audio {
                        ff_audio.set_active(false);
                    }
                    if let Some(controls) = &self.audio_controls {
                        controls.set_stall_gain(1.0);
                    }
                    self.fast_forward_present_gate.reset();
                    self.invalidate_present_cache();
                }
            }
            self.fast_forward_active
        }

        fn poll_pak_restore(&mut self) {
            let Some(file_name) = self.accessories.take_pak_restore_request() else {
                return;
            };
            if self.netplay.is_some() {
                self.accessories.publish_pak_restore_result(Err(
                    "Leave the match to restore a Controller Pak backup.".to_owned(),
                ));
                return;
            }
            let Some(file) = self.controller_pak_file.upgrade() else {
                self.accessories.publish_pak_restore_result(Err(
                    "Controller Pak is not mounted in this session.".to_owned(),
                ));
                return;
            };
            let result = match file.restore_backup(&file_name) {
                Ok(restored_pak) => {
                    fn64_abi::attach_controller_pak(0, restored_pak);
                    Ok(file_name)
                }
                Err(err) => Err(err.to_string()),
            };
            self.accessories.publish_pak_restore_result(result);
        }

        /// One real-time VI pump: drive UDP even when the next VI edge is
        /// still in the future, then advance or resume one field.
        fn emu_pump(&mut self, endpoint: &Endpoint) -> Flow {
            let now_t = std::time::Instant::now();
            self.poll_pak_restore();
            let fast_forward = self.sync_fast_forward(now_t);
            if let Some(netplay) = &mut self.netplay {
                let config = *netplay.config();
                let status = netplay.poll_network(now_t, |port| {
                    Self::sample_netplay_pad(config, &self.pad_latch, port)
                });
                let soak = netplay.soak_status(now_t);
                let gain = self.stall_fade.update(netplay.is_stalled(), now_t);
                if let Some(controls) = &self.audio_controls {
                    controls.set_stall_gain(gain);
                }
                match status {
                    Ok(NetplayStatus::Ready) if soak == SoakStatus::Running => {}
                    Ok(_) if soak == SoakStatus::Finished => {
                        self.exit_path = "netplay-soak-complete";
                        return Flow::Exit;
                    }
                    Ok(_) => {
                        self.netplay_was_stalled = true;
                        return Flow::Continue;
                    }
                    Err(error) => return self.exit_netplay(error),
                }
                if fn64_abi::controller_input_wait().is_none() {
                    self.resume_netplay_clock(now_t);
                }
            }

            let interval = fn64_abi::vi_field_interval()
                .or_else(|| self.in_flight_field.as_ref()?.start_interval);
            let Some(interval) = interval.filter(|_| {
                self.boot_held_advance.is_none()
                    && (self.in_flight_field.is_some() || fn64_abi::controller_input_wait().is_none())
            }) else {
                if let Some(ps) = &self.play_script {
                    ps.prepare_next_field();
                }
                return match self.boot_step() {
                    Ok(AdvanceDisposition::Ready) => {
                        self.resume_netplay_clock(now_t);
                        Flow::Continue
                    }
                    Ok(AdvanceDisposition::Stalled) => {
                        self.netplay_was_stalled = true;
                        Flow::Continue
                    }
                    Err(error) => self.exit_pump_error(error),
                };
            };

            let wall_clock = self.emulated_wall_clock.get_or_insert_with(|| {
                crate::timing::EmulatedWallClock::new(fn64_abi::emulated_now(), now_t)
            });
            let scheduled_deadline = if fast_forward {
                now_t
            } else {
                fn64_abi::next_vi_instant().map_or(now_t, |edge| wall_clock.deadline(edge))
            };
            if !fast_forward && self.in_flight_field.is_none() && now_t < scheduled_deadline {
                return Flow::Continue;
            }
            let reanchored = !fast_forward
                && self.in_flight_field.is_none()
                && wall_clock.forgive_lag(scheduled_deadline, now_t);
            if self.in_flight_field.is_none() {
                self.pump_census.before_pump(now_t, scheduled_deadline);
            }
            let perf_start = self.perf.begin(now_t, scheduled_deadline);
            if let Some(ps) = &self.play_script {
                ps.prepare_next_field();
            }
            let play_cpu_start = self
                .play_script
                .as_ref()
                .and_then(|_| fn64_abi::thread_cpu_time());
            let outcome = match self.pump_field() {
                Ok(Some(outcome)) => outcome,
                Ok(None) => {
                    self.netplay_was_stalled = true;
                    return Flow::Continue;
                }
                Err(error) => return self.exit_pump_error(error),
            };
            if let Some(netplay) = &mut self.netplay {
                netplay.note_field();
            }
            #[cfg(not(fn64_game_linked))]
            self.early_play.note_field();
            #[cfg(not(fn64_game_linked))]
            if let crate::quick_launch::Launch::Running(launch) = &mut self.quick_launch {
                let displayed = self.rgba_holds_a_frame.then_some(self.rgba.as_slice());
                if let Err(error) = launch.field(self.port_mask.load_mask(), displayed) {
                    eprintln!("[fn64-shell] Quick Launch ended: {error}");
                    launch.on_user_input();
                }
                if !launch.warping() {
                    self.quick_launch = crate::quick_launch::Launch::Inactive;
                }
            }
            self.resume_netplay_clock(std::time::Instant::now());
            let wall_clock = self
                .emulated_wall_clock
                .expect("a paced field has a wall epoch");
            // The HUD pairs each completed pump's cost with the preceding interval.
            let mut hud_interval = None;
            if let Some(previous) = self.last_pump_started.replace(now_t) {
                let elapsed = now_t.duration_since(previous);
                self.frame_intervals.record(elapsed);
                hud_interval = Some(elapsed);
            }
            // Scanout production is independent of presentation: drain every
            // pump so suppression cannot retain unbounded observations.
            // Interleaving closed: the audio callback pushes underrun
            // observations BEFORE incrementing the cumulative health atomics
            // (`crates/fn64-audio/src/lib.rs`), so snapshotting `audio_stream_health()`
            // BEFORE draining observations guarantees every slot counted in
            // `play_audio_health` already has its observation enqueued.
            let play_audio_health = self
                .play_script
                .as_ref()
                .and_then(|_| fn64_abi::audio_stream_health());
            self.drain_vi_scanout_trace();
            self.drain_audio_underrun_trace();
            let completed_at = std::time::Instant::now();
            let pump_wall = completed_at.saturating_duration_since(now_t);
            if let Some(ps) = self.play_script.as_mut() {
                let play_cpu_dur = play_cpu_start
                    .zip(fn64_abi::thread_cpu_time())
                    .map(|(start, end)| end.saturating_sub(start));
                let ai_buffers_now = fn64_abi::audio_output_stats().ai_buffers;
                let ai_buffers_grew = ai_buffers_now > self.play_last_ai_buffers;
                self.play_last_ai_buffers = ai_buffers_now;
                let ai_busy = ai_buffers_grew
                    || self
                        .play_audio_metrics
                        .as_ref()
                        .is_some_and(|m| m.ever_activated() && !m.in_idle_gap());
                let obs = std::mem::take(&mut self.play_script_field_audio_obs);
                let dropped_obs = std::mem::take(&mut self.play_script_field_audio_dropped);
                let audio_stream_hz = fn64_abi::audio_rates().map(|(_, stream)| stream);
                ps.finish_field(
                    pump_wall,
                    play_cpu_dur,
                    completed_at,
                    self.ui.window_open,
                    self.ui.surface_occluded,
                    self.ui.window_minimized,
                    self.ui.window_focused,
                    self.ui.occlusion_epoch,
                    play_audio_health,
                    audio_stream_hz,
                    &obs,
                    dropped_obs,
                    ai_busy,
                );
            }
            // A stopped beam has no next deadline. Budget the completed
            // pump at its old rate and re-anchor wall time on restart.
            let following_field =
                vi_field_wall_duration(fn64_abi::vi_field_interval().unwrap_or(interval));
            let following = fn64_abi::next_vi_instant().map(|edge| (wall_clock.deadline(edge), edge));
            if following.is_none() {
                self.emulated_wall_clock = None;
                self.last_pump_started = None;
            }
            self.perf.complete(perf_start, pump_wall, following_field, following);
            #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
            self.play_completed();
            // Outside `pump_wall`, so the diagnostic byte traversal is not
            // charged to emulated work; includes the bounded window's final pump.
            let (present_dependency, suppress_pump_redraw) = self.pump_redraw_decision();
            // Pump cost, not frame interval: a breach here is a real missed
            // deadline (see `print_present_heartbeat`).
            if pump_wall > following_field {
                self.pumps_over_budget += 1;
            }
            self.pump_times.record(pump_wall);
            self.session_perf.record(pump_wall, following_field);
            if let Some(interval) = hud_interval {
                self.hud_timing.record(interval, pump_wall);
            }
            #[cfg(feature = "field-costs")]
            if let Some((_, edge)) = following {
                self.pump_census.costs.deadline(edge.get(), following_field);
            }
            if self.pump_census.after_pump(
                pump_wall,
                outcome.steps,
                outcome.swapped,
                now_t,
                scheduled_deadline,
                following.map_or(now_t + pump_wall, |(deadline, _)| deadline),
                reanchored,
                present_dependency,
            ) {
                // Bounded run. The DPC copy census reports from an `atexit`
                // hook this path does not reach; ask it directly. The run ends
                // through the one teardown path, on this thread, before its
                // TLS (and the executor's guest coroutines) can drop.
                fn64_abi::dpc_copy_census::report_now();
                self.exit_path = "pump-census-window-complete";
                self.drain_reports_on_exit = true;
                return Flow::Exit;
            }
            self.pump_steps_total = self.pump_steps_total.saturating_add(outcome.steps);
            self.pump_steps_max = self.pump_steps_max.max(outcome.steps);
            self.pump_step_samples += 1;
            if outcome.swapped {
                self.last_swap_count = fn64_abi::vi_swap_count();
            }
            // Record exactly once per completed VI field (never on boot steps,
            // mid-field yields, or netplay stalls) so cadence inference stays exact.
            if let Some(ctrl) = &self.wgpu_control {
                ctrl.interpolation().record_vi_field(
                    fn64_render_wgpu::ViSwapCount::new(fn64_abi::vi_swap_count()),
                    self.vi_standard,
                );
            }
            self.report_av_sync_landmarks();
            let play_wants_pin = self
                .play_script
                .as_ref()
                .is_some_and(|ps| ps.wants_pin_hash(ps.current_field_number()));
            if self.ui.surface_occluded {
                // Hidden windows can stop receiving RedrawRequested. CPU-side
                // diagnostics still consume each completed field. Play-script
                // picture counters count strictly on acknowledged game-surface
                // presents, so occluded fields must not synthesize presents.
                if self.needs_every_presentation() {
                    self.publish_frame(endpoint);
                }
            } else if (!suppress_pump_redraw || play_wants_pin)
                && self
                    .fast_forward_present_gate
                    .should_publish(std::time::Instant::now(), fast_forward)
            {
                self.publish_frame(endpoint);
            }
            #[cfg(not(fn64_game_linked))]
            if let Some(states) = &mut self.save_states {
                states.refresh_play_time();
                if states.poll() {
                    self.invalidate_present_cache();
                }
            }
            if let Some(ps) = self.play_script.as_mut() {
                if ps.is_complete() {
                    self.exit_path = "play-script-complete";
                    self.drain_reports_on_exit = true;
                    return Flow::Exit;
                }
                if ps.should_pause_for_play_window_start() {
                    ps.mark_play_window_pause();
                    return Flow::Exit;
                }
            }
            self.settle_frame_trip()
        }

        fn save_state(
            &mut self,
            slot: fn64_ui::couch::StateSlot,
            thumbnail: Option<crate::save_preview::Thumbnail>,
        ) {
            #[cfg(not(fn64_game_linked))]
            if let Some(states) = &mut self.save_states {
                states.save(slot, thumbnail);
                self.invalidate_present_cache();
                return;
            }
            #[cfg(fn64_game_linked)]
            let _ = thumbnail;
            self.refuse_save_state("save", slot);
        }

        fn load_state(
            &mut self,
            slot: fn64_ui::couch::StateSlot,
            thumbnail: Option<crate::save_preview::Thumbnail>,
        ) {
            #[cfg(not(fn64_game_linked))]
            if let Some(states) = &mut self.save_states {
                if states.restore(
                    crate::save_states::Restore::Slot(slot),
                    thumbnail,
                    &mut self.perf,
                ) {
                    self.follow_loaded_timeline();
                }
                self.invalidate_present_cache();
                return;
            }
            #[cfg(fn64_game_linked)]
            let _ = thumbnail;
            self.refuse_save_state("load", slot);
        }

        fn undo_load(&mut self, thumbnail: Option<crate::save_preview::Thumbnail>) {
            #[cfg(not(fn64_game_linked))]
            if let Some(states) = &mut self.save_states {
                if states.restore(crate::save_states::Restore::Undo, thumbnail, &mut self.perf) {
                    self.follow_loaded_timeline();
                }
                self.invalidate_present_cache();
                return;
            }
            #[cfg(fn64_game_linked)]
            let _ = thumbnail;
            self.save_state_board.refuse("undo load");
            self.invalidate_present_cache();
        }

        fn redo_load(&mut self, thumbnail: Option<crate::save_preview::Thumbnail>) {
            #[cfg(not(fn64_game_linked))]
            if let Some(states) = &mut self.save_states {
                if states.restore(crate::save_states::Restore::Redo, thumbnail, &mut self.perf) {
                    self.follow_loaded_timeline();
                }
                self.invalidate_present_cache();
                return;
            }
            #[cfg(fn64_game_linked)]
            let _ = thumbnail;
            self.save_state_board.refuse("redo load");
            self.invalidate_present_cache();
        }

        fn save_auto_state(&mut self, thumbnail: Option<crate::save_preview::Thumbnail>) {
            #[cfg(not(fn64_game_linked))]
            if let Some(states) = &mut self.save_states {
                let _ = states.save_auto(thumbnail, self.netplay.is_some());
                self.invalidate_present_cache();
            }
            #[cfg(fn64_game_linked)]
            let _ = thumbnail;
        }

        fn load_auto_state(&mut self, thumbnail: Option<crate::save_preview::Thumbnail>) {
            #[cfg(not(fn64_game_linked))]
            if let Some(states) = &mut self.save_states {
                if states.load_auto(thumbnail, self.netplay.is_some()) {
                    self.perf.loaded();
                    self.follow_loaded_timeline();
                }
                self.invalidate_present_cache();
                return;
            }
            #[cfg(fn64_game_linked)]
            let _ = thumbnail;
            self.save_state_board.refuse("load Auto-Save");
            self.invalidate_present_cache();
        }

        fn refuse_save_state(&mut self, verb: &str, slot: fn64_ui::couch::StateSlot) {
            self.save_state_board
                .refuse(&format!("{verb} {}", crate::save_states::slot_name(slot)));
            self.invalidate_present_cache();
        }

        /// Guest time and counters just jumped, usually backward. Everything
        /// here that paces or compares against them starts over.
        #[cfg(not(fn64_game_linked))]
        fn follow_loaded_timeline(&mut self) {
            self.geometry_playback.reset();
            self.field_history = Default::default();
            self.emulated_wall_clock = None;
            self.boot_held_advance = None;
            self.last_swap_count = fn64_abi::vi_swap_count();
            self.last_watcher_swap_count = 0;
            if let Some(driver) = &mut self.rdram_watcher_driver {
                driver.reset_history();
            }
            self.last_interp_swap_count = 0;
            if let Some(control) = &self.wgpu_control {
                control.interpolation().reset_history();
            }
        }

        fn report_av_sync_landmarks(&mut self) {
            if !self.reported_audio_sync_landmark {
                if let Some(landmark) = fn64_abi::audio_sync_landmark() {
                    if landmark.predicted_playback_at.is_some() || landmark.dropped_before_playback
                    {
                        // From "now" TO the predicted instant: positive means
                        // the DAC instant is still ahead.
                        let playback_delta_ms = landmark.predicted_playback_at.map(|at| {
                            crate::av_sync::signed_delta_ms(std::time::Instant::now(), at)
                        });
                        let landmark_cycle = crate::av_sync::landmark_cycle(
                            landmark.dma_started_at.map(fn64_runtime::Cycles::get),
                            landmark.start_dacrate,
                            landmark.retimed_after_start,
                            landmark.guest_frame_offset,
                            fn64_runtime::CPU_CLOCK_HZ,
                            fn64_abi::vi_clock_hz(),
                        );
                        eprintln!(
                            "[fn64-av-sync] landmark dma={} guest_frame={} \
                             dma_start={:?} landmark_cycle={landmark_cycle:?} \
                             playback_from_report_ms={playback_delta_ms:?} dropped={} \
                             retimed={} (negative playback delta means the predicted DAC \
                             instant already passed)",
                            landmark.dma_id.get(),
                            landmark.guest_frame_offset,
                            landmark.dma_started_at.map(fn64_runtime::Cycles::get),
                            landmark.dropped_before_playback,
                            landmark.retimed_after_start,
                        );
                        self.presentation_trace.record_audio_cue(
                            landmark,
                            fn64_abi::audio_presentation_state(),
                            std::time::Instant::now(),
                        );
                        if let Some(dir) = self.av_sync_frame_dump_dir.as_ref() {
                            if let Err(error) = std::fs::create_dir_all(dir) {
                                eprintln!(
                                    "[fn64-av-sync] failed to create frame dump directory \
                                     {dir:?}: {error}"
                                );
                            } else {
                                let file = "audio-landmark-latest-cached-present.png";
                                match crate::screenshot::capture(
                                    dir,
                                    file,
                                    self.fb_width,
                                    self.fb_height,
                                    &self.rgba,
                                    self.rgba_holds_a_frame,
                                ) {
                                    Ok(path) => eprintln!(
                                        "[fn64-av-sync] captured latest cached presentation at \
                                         {path:?}"
                                    ),
                                    Err(error) => eprintln!(
                                        "[fn64-av-sync] cached-frame capture failed: {error}"
                                    ),
                                }
                            }
                        }
                        self.reported_audio_sync_landmark = true;
                        self.audio_sync_landmark = Some(landmark);
                    }
                }
            }
            if !self.reported_av_sync_pair {
                if let (Some(audio), Some(video)) =
                    (self.audio_sync_landmark, self.video_sync_landmark)
                {
                    let audio_cycle = crate::av_sync::landmark_cycle(
                        audio.dma_started_at.map(fn64_runtime::Cycles::get),
                        audio.start_dacrate,
                        audio.retimed_after_start,
                        audio.guest_frame_offset,
                        fn64_runtime::CPU_CLOCK_HZ,
                        fn64_abi::vi_clock_hz(),
                    );
                    // From the audio cue TO the video cue: positive means the
                    // video cue follows the audio cue.
                    let host_phase_ms = audio.predicted_playback_at.map(|audio_wall| {
                        crate::av_sync::signed_delta_ms(audio_wall, video.presented_at)
                    });
                    let guest_phase_cycles =
                        audio_cycle.map(|cycle| video.retrace_at.get() as f64 - cycle);
                    eprintln!(
                        "[fn64-av-sync] pair video_minus_audio_host_ms={host_phase_ms:?} \
                         video_minus_audio_guest_cycles={guest_phase_cycles:?} \
                         audio_dropped={} audio_retimed={} \
                         (positive means the selected video cue follows the audio cue)",
                        audio.dropped_before_playback, audio.retimed_after_start,
                    );
                    self.presentation_trace.record_av_cue_pair(
                        audio,
                        video,
                        fn64_abi::audio_presentation_state(),
                    );
                    self.reported_av_sync_pair = true;
                }
            }
        }

        fn build_debug_telemetry(&self) -> Option<crate::flight_recorder::DebugUiTelemetry> {
            let fr = self.flight_recorder.as_ref()?;
            let snap = fr.debug_snapshot(self.active_renderer);
            let tex = self
                .wgpu_control
                .as_ref()
                .map(|c| c.texture_pack_stats())
                .unwrap_or_default();
            let watcher_summary = self
                .rdram_watcher_driver
                .as_ref()
                .map(crate::rich_presence::RdramWatcherDriver::summary)
                .unwrap_or_default();
            Some(crate::flight_recorder::DebugUiTelemetry {
                simulation_policy_digest_hex: snap.simulation_policy_digest_hex.map(str::to_owned),
                recording_active: snap.recording_active,
                recorded_polls: snap.recorded_polls,
                last_state_digest_hex: snap.last_state_digest_hex.map(str::to_owned),
                last_export_path: snap.last_export_path.map(str::to_owned),
                status_message: snap.status_message.map(str::to_owned),
                texture_dump_enabled: tex.dump_enabled,
                textures_dumped: tex.dumped_count,
                texture_overrides_indexed: tex.indexed_overrides,
                texture_dump_dir: tex.dump_dir.map(|p| p.display().to_string()),
                rich_presence_details: watcher_summary
                    .current_presence
                    .as_ref()
                    .map(|p| p.details.clone()),
                rich_presence_state: watcher_summary
                    .current_presence
                    .and_then(|p| p.state),
                rdram_watchers_count: watcher_summary.watch_count,
                achievements_unlocked: watcher_summary.achievements_unlocked,
            })
        }

        /// Whether the game may end because the player leaves it. Every save is
        /// on disk by then, or the player has read which one is not.
        ///
        /// The interleaving closed here: the window asks for a restart while a
        /// field runs that writes to the pak, and the flush after that field
        /// fails. The window cannot know, so it must not decide. This runs on
        /// `fn64-emu` between two fields, and if it returns `true` no other
        /// field follows, so nothing is written after this last flush.
        fn may_leave(&mut self, read: &crate::leave::Read) -> bool {
            let unsettled = finished_flash_waits();
            if unsettled {
                self.cartridge_flush.note_write();
            }
            if !self.holds_no_save_back(read) {
                return false;
            }
            // Only now: a match compares this state with the other players', so
            // a question that the game survives must not change it. If the disk
            // then refuses the write, the save is worth more than the match.
            settle_finished_flash();
            !unsettled || self.holds_no_save_back(read)
        }

        fn holds_no_save_back(&mut self, read: &crate::leave::Read) -> bool {
            let board = &self.save_state_board;
            // Both, so that the player reads everything at once.
            let pak = self
                .controller_pak_file
                .upgrade()
                .is_none_or(|file| self.controller_pak_flush.before_quit(&file, board, read));
            let cartridge = self
                .cartridge_flush
                .before_quit(fn64_abi::flush_save(), board, read);
            pak && cartridge
        }

        fn ready_info(&mut self, knobs: &crate::cli::Knobs) -> ReadyInfo {
            let profile_paths = &self.effective_profile_paths;
            ReadyInfo {
                #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
                recording: self.recording.as_ref().map(|r| Arc::downgrade(&r.live)).unwrap_or_default(),
                title: self.identity.display_title().to_owned(),
                save_chip: format!("{:?}", self.save_chip),
                save_states: self.save_state_board.clone(),
                icon_rgba: self.identity.icon_rgba(crate::app_identity::ICON_SIZE),
                video: self.video.clone(),
                audio: self.audio.clone(),
                config_dir_override: profile_paths
                    .is_isolated()
                    .then(|| profile_paths.config_dir().map(std::path::Path::to_path_buf))
                    .flatten(),
                title_settings: self.title_settings.take(),
                audio_controls: self.audio_controls.clone(),
                active_renderer: self.active_renderer,
                engine: self.perf.execution_lane().into(),
                screenshot_dir: crate::screenshot::resolve_dir(
                    knobs
                        .video
                        .screenshot_dir
                        .as_ref()
                        .and_then(|path| path.to_str()),
                ),
                census_armed: self.pump_census.armed(),
                needs_every_presentation: self.needs_every_presentation(),
                netplay_active: self.netplay.is_some(),
                mod_profile_pinned: self.mod_profile_pinned,
                debug_ui_enabled: knobs.debug.ui,
                debug_telemetry: self.build_debug_telemetry(),
                netplay_relay_url: knobs.netplay_relay_url.clone(),
            }
        }
    }

    type Endpoint = EmulationEndpoint<ReadyInfo, FramePayload, EmuCommand>;

    impl PacedEmulator<ReadyInfo, FramePayload, EmuCommand> for Shell {
        fn schedule(&mut self) -> Schedule {
            if !self.started {
                return Schedule::Idle;
            }
            let now = std::time::Instant::now();
            self.poll_pak_restore();
            let fast_forward = self.sync_fast_forward(now);
            let network_deadline = self
                .netplay
                .as_ref()
                .map(|netplay| netplay.next_poll_deadline(now));
            if let Some(netplay) = &self.netplay {
                if netplay.is_stalled() {
                    return Schedule::for_poll_or_frame(
                        true,
                        Some(netplay.next_poll_deadline(now)),
                        None,
                    );
                }
            }
            if fast_forward || self.in_flight_field.is_some() || self.boot_held_advance.is_some() {
                return Schedule::Now;
            }
            let Some(next_vi) = fn64_abi::next_vi_instant() else {
                if fn64_abi::next_runnable_priority().is_none()
                    && fn64_abi::next_device_deadline().is_none()
                    && fn64_abi::controller_input_wait().is_none()
                {
                    return Schedule::for_poll_or_frame(false, network_deadline, None);
                }
                return Schedule::Now;
            };
            let current = fn64_abi::emulated_now();
            let wall_clock = *self
                .emulated_wall_clock
                .get_or_insert_with(|| crate::timing::EmulatedWallClock::new(current, now));
            let deadline = wall_clock.deadline(next_vi);
            Schedule::for_poll_or_frame(false, network_deadline, Some(deadline))
        }

        fn pump(&mut self, endpoint: &Endpoint) -> Flow {
            let flow = self.emu_pump(endpoint);
            if let Some(driver) = self.audio_pack_driver.as_mut() {
                driver.poll(self.rdram.bytes());
            }
            if let Some(driver) = self.rdram_watcher_driver.as_mut() {
                let swap_count = fn64_abi::vi_swap_count();
                if swap_count < self.last_watcher_swap_count {
                    self.last_watcher_swap_count = 0;
                    driver.reset_history();
                }
                if swap_count > self.last_watcher_swap_count {
                    self.last_watcher_swap_count = swap_count;
                    driver.poll(self.rdram.bytes(), swap_count);
                }
            }
            if let Some(ctrl) = &self.wgpu_control {
                if ctrl.interpolation().has_hook() {
                    let swap_count = fn64_abi::vi_swap_count();
                    if swap_count < self.last_interp_swap_count {
                        self.last_interp_swap_count = 0;
                        ctrl.interpolation().reset_history();
                    }
                    if swap_count > self.last_interp_swap_count {
                        self.last_interp_swap_count = swap_count;
                        match ctrl.capture_guest_tick_transforms(self.rdram.bytes(), swap_count) {
                            Ok(_) => self.interp_capture_error_logged = false,
                            Err(err) if !self.interp_capture_error_logged => {
                                self.interp_capture_error_logged = true;
                                eprintln!(
                                    "[fn64-shell] ERROR: transform interpolation capture failed at swap {swap_count}: {err}"
                                );
                            }
                            Err(_) => {}
                        }
                    }
                }
            }
            if let Some(file) = self.controller_pak_file.upgrade() {
                self.controller_pak_flush
                    .note(file.flush_port_one(), &self.save_state_board);
            }
            self.cartridge_flush.note(&self.save_state_board);
            flow
        }

        fn command(&mut self, endpoint: &Endpoint, command: EmuCommand) -> Flow {
            if command.cancels_quick_launch() {
                self.cancel_quick_launch();
            }
            #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
            if self.recording.is_some() {
                self.play_command(&command);
            }
            match command {
                EmuCommand::Start {
                    worker_presentation,
                    gpu_backend,
                    gpu_adapter,
                } => {
                    // Start follows the window's first controller sync. At ABI boot
                    // the port latch still contains only the keyboard default.
                    #[cfg(not(fn64_game_linked))]
                    if self.quick_launch.pending()
                        && self.fast_forward_block() == FastForwardBlockReason::Eligible
                    {
                        self.sync_live_ports();
                        self.quick_launch = crate::quick_launch::Launch::Inactive;
                        if let Some(states) = &self.save_states {
                            let launch = states.start_quick_launch(
                                &self.effective_profile_paths,
                                self.port_mask.load_mask(),
                            );
                            if launch.warping() {
                                self.quick_launch = crate::quick_launch::Launch::Running(launch);
                            } else {
                                self.follow_loaded_timeline();
                            }
                        }
                    }
                    self.started = true;
                    self.worker_presentation = worker_presentation;
                    if let Some(ps) = self.play_script.as_mut() {
                        ps.set_gpu_info(gpu_backend.to_owned(), gpu_adapter);
                    }
                }
                EmuCommand::UserInput => {}
                EmuCommand::Ui(ui) => {
                    self.ui = ui;
                    if let Some(ps) = self.play_script.as_mut() {
                        ps.observe_ui(
                            ui.window_open,
                            ui.surface_occluded,
                            ui.window_minimized,
                            ui.window_focused,
                            ui.occlusion_epoch,
                        );
                    }
                }
                EmuCommand::Video(video) => self.update_video(*video),
                EmuCommand::InvalidatePresentCache => self.invalidate_present_cache(),
                EmuCommand::SaveState { slot, thumbnail } => self.save_state(slot, thumbnail),
                EmuCommand::LoadState { slot, thumbnail } => self.load_state(slot, thumbnail),
                EmuCommand::SaveAuto { thumbnail } => self.save_auto_state(thumbnail),
                EmuCommand::LoadAuto { thumbnail } => self.load_auto_state(thumbnail),
                EmuCommand::UndoLoad { thumbnail } => self.undo_load(thumbnail),
                EmuCommand::RedoLoad { thumbnail } => self.redo_load(thumbnail),
                EmuCommand::Leave { path, read } => {
                    if self.may_leave(&read) {
                        self.exit_path = path;
                        return Flow::Exit;
                    }
                    endpoint.stay();
                }
                EmuCommand::Presented(report) => self.on_present_report(report),
                EmuCommand::Debug(cmd) => {
                    if !allows_debug_flight_command(self.mod_profile_pinned, &cmd) {
                        eprintln!(
                            "[fn64-shell] flight recording and bundle export are disabled during mod-profile sessions"
                        );
                        return Flow::Continue;
                    }
                    if let Some(fr) = self.flight_recorder.as_mut() {
                        match cmd {
                            crate::overlay::DebugCommand::ToggleFlightRecording => {
                                let msg = "Live controller poll capture is not yet wired to the shell pump";
                                eprintln!("[fn64-shell] {msg}");
                                fr.set_status_message(msg);
                            }
                            crate::overlay::DebugCommand::CaptureStateDigest => {
                                let poll = fn64_abi::last_committed_controller_poll()
                                    .map_or(0, |c| c.ordinal.get());
                                match fn64_abi::simulation_state_digest() {
                                    Ok(digest) => fr.record_state_digest(poll, digest),
                                    Err(err) => fr.set_status_message(format!(
                                        "State digest unavailable: {err:?}"
                                    )),
                                }
                            }
                            crate::overlay::DebugCommand::ExportBugReportBundle => {
                                if self.mod_profile_pinned {
                                    let msg = "Flight bundle export is disabled during mod-profile sessions";
                                    eprintln!("[fn64-shell] {msg}");
                                    fr.set_status_message(msg);
                                } else if let Err(err) = fr.export_bundle() {
                                    eprintln!("[fn64-shell] flight bundle export failed: {err}");
                                    fr.set_status_message(format!("Export failed: {err}"));
                                }
                            }
                            crate::overlay::DebugCommand::ToggleTextureDump => {
                                if let Some(ctrl) = &self.wgpu_control {
                                    let next = !ctrl.texture_dump_enabled();
                                    match ctrl.set_texture_dump_enabled(next) {
                                        Ok(()) => {
                                            let msg = if next {
                                                "Saving textures to disk"
                                            } else {
                                                "Texture dump paused"
                                            };
                                            fr.set_status_message(msg);
                                        }
                                        Err(err) => {
                                            eprintln!(
                                                "[fn64-shell] texture dump toggle failed: {err}"
                                            );
                                            fr.set_status_message(format!(
                                                "Texture dump failed: {err}"
                                            ));
                                        }
                                    }
                                } else {
                                    fr.set_status_message(
                                        "Texture dumping requires the wgpu renderer backend",
                                    );
                                }
                            }
                        }
                    } else {
                        eprintln!(
                            "[fn64-shell] ignoring {cmd:?}: flight recorder session is not initialized (pass --debug-ui)"
                        );
                    }
                }
                EmuCommand::Shutdown { path, exit_code } => {
                    self.exit_path = path;
                    if exit_code.is_some() {
                        self.exit_code = exit_code;
                    }
                    return Flow::Exit;
                }
            }
            Flow::Continue
        }

        fn disconnected(&mut self) {
            self.exit_path = "window-session-dropped";
        }

        fn before_wait(&mut self) {
            self.pump_census
                .callback_boundary(CallbackPhase::AwaitWake, "emu_wait");
        }

        fn timed_wait(&mut self, sample: crate::emulation_session::TimedWait) {
            self.perf.timed_wait(sample);
        }

        fn after_wait(&mut self) {
            self.pump_census
                .callback_boundary(CallbackPhase::Dispatch, "emu_wake");
        }
    }

    /// The ABI's non-fallible process-exit steps, owed by whichever thread
    /// booted it: stop the audio backend (its realtime callback), then cancel
    /// live DPC retirement, join the renderer workers, and detach guest
    /// coroutines before that thread's TLS could force-unwind them.
    struct LiveAbiTeardown {
        mounted_cartridge: Option<crate::cartridge_file::MountedCartridge>,
        controller_pak_file: Option<std::rc::Rc<crate::save_file::ControllerPakFile>>,
    }

    /// Whether the FlashRAM has finished a write or an erase that the game has
    /// not looked at yet, so that no storage has it.
    fn finished_flash_waits() -> bool {
        let pending = fn64_abi::flash_evidence_snapshot().pending;
        pending.is_some_and(|operation| operation.ready_at.get() <= fn64_abi::sim_time())
    }

    /// Hand that to the storage, before the last flush.
    fn settle_finished_flash() {
        if !std::thread::panicking() && fn64_abi::session_crash().is_none() {
            fn64_abi::settle_flash_at_current_time();
        }
    }

    impl TerminalTeardown for LiveAbiTeardown {
        type Stopped = fn64_abi::TerminalAudioProbes;
        type Sealed = (fn64_runtime::ProcessExitSummary, Option<String>);

        fn stop(&mut self) -> Self::Stopped {
            fn64_abi::stop_audio_backend_for_process_exit()
        }

        fn seal(&mut self) -> Self::Sealed {
            let _ = crate::netplay::set_mod_profile_session_active(false);
            #[cfg(not(fn64_game_linked))]
            fn64_session::disable_observed_code_recording();
            settle_finished_flash();
            let crash = fn64_abi::session_crash();
            let flush_err = crate::save_file::flush_save_storage_at_exit(crash, || {
                if std::thread::panicking() {
                    return (Err("not written during panic".into()), Ok(()));
                }
                let cartridge = self.mounted_cartridge.take().map_or_else(
                    || fn64_abi::flush_save().map_err(|err| err.to_string()),
                    |mounted| mounted.flush_or_rescue(),
                );
                let controller_pak = self
                    .controller_pak_file
                    .take()
                    .map_or(Ok(()), |file| file.flush_or_rescue());
                (cartridge, controller_pak)
            });
            if let Some(ref err) = flush_err {
                use std::io::Write as _;
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "[fn64-shell] ERROR: save storage not flushed on exit: {err}"
                );
            }
            let exit = fn64_abi::prepare_process_exit();
            (exit, flush_err)
        }

        fn sealed_on_drop(&mut self, (exit, _flush_err): Self::Sealed) {
            use std::io::Write as _;
            let _ = writeln!(
                std::io::stderr().lock(),
                "[fn64-exit-diagnostic] path=unwind threads={} detached={} left_un_detached={}",
                exit.threads,
                exit.detached_coroutines,
                exit.threads - exit.detached_coroutines,
            );
        }
    }

    type AbiTeardown = TeardownGuard<LiveAbiTeardown>;

    /// A booted shell that is never dropped. `boot_thread0` was promised that
    /// guest RDRAM outlives every coroutine and renderer worker that may still
    /// name it, i.e. lives to process exit. Holding the shell this way keeps
    /// that promise on every exit path, including an unwind, where the
    /// [`AbiTeardown`] declared after it drops first and the shell not at all.
    type BootedShell = std::mem::ManuallyDrop<Shell>;

    /// Upper bound on waiting, after the pump ends the run, for the window's
    /// report of the newest frame already published.
    const FINAL_REPORT_DRAIN: std::time::Duration = std::time::Duration::from_millis(250);

    impl Shell {
        /// The pump ended the run while the window may still be presenting
        /// (or about to report) the newest published frame. Settle that
        /// report before the final summaries so the last heartbeat and the
        /// present counters cover it; a stalled or occluded window costs at
        /// most [`FINAL_REPORT_DRAIN`].
        fn drain_final_reports(&mut self, endpoint: &Endpoint) {
            if !self.drain_reports_on_exit {
                return;
            }
            let target = self.frame_seq;
            let end = endpoint.drain_until(
                std::time::Instant::now() + FINAL_REPORT_DRAIN,
                self.last_reported_seq >= target,
                |command| match command {
                    EmuCommand::Presented(report) => {
                        self.on_present_report(report);
                        self.last_reported_seq >= target
                    }
                    EmuCommand::Shutdown { exit_code, .. } => {
                        if exit_code.is_some() && self.exit_code.is_none() {
                            self.exit_code = exit_code;
                        }
                        true
                    }
                    EmuCommand::Ui(ui) => {
                        self.ui = ui;
                        if let Some(ps) = self.play_script.as_mut() {
                            ps.observe_ui(
                                ui.window_open,
                                ui.surface_occluded,
                                ui.window_minimized,
                                ui.window_focused,
                                ui.occlusion_epoch,
                            );
                        }
                        false
                    }
                    command @ EmuCommand::Debug(_) => {
                        self.command(endpoint, command);
                        false
                    }
                    EmuCommand::Start { .. }
                    | EmuCommand::Video(_)
                    | EmuCommand::SaveState { .. }
                    | EmuCommand::LoadState { .. }
                    | EmuCommand::SaveAuto { .. }
                    | EmuCommand::LoadAuto { .. }
                    | EmuCommand::UndoLoad { .. }
                    | EmuCommand::RedoLoad { .. }
                    | EmuCommand::Leave { .. }
                    | EmuCommand::UserInput
                    | EmuCommand::InvalidatePresentCache => false,
                },
            );
            if end != crate::emulation_session::DrainEnd::Satisfied {
                println!(
                    "[fn64-shell] final present drain ended {end:?}: last reported frame {} of {target}",
                    self.last_reported_seq
                );
            }
        }
    }

    fn snapshot_play_instruction_counters() -> (u64, u64) {
        #[cfg(any(fn64_runtime_rom, fn64_cpu_runtime))]
        {
            (
                fn64_abi::recompiled::canonical_block_charged_instructions_v1().unwrap_or(0),
                fn64_abi::recompiled::batched_idle_instructions(),
            )
        }
        #[cfg(not(any(fn64_runtime_rom, fn64_cpu_runtime)))]
        {
            (0, 0)
        }
    }

    /// Drive `run_paced` for a play-script session, splitting `measure_cpu_run`
    /// into at most two segments (pre-window boot + measured play window) so
    /// `play_native_share` measures strictly `[play_start_field ..= fields_run]`
    /// without per-field `RunState` allocation overhead.
    fn run_play_script_paced(shell: &mut Shell, endpoint: &Endpoint) {
        let Some(play_start_field) = shell.play_script.as_ref().map(|ps| ps.play_start_field())
        else {
            run_paced(&mut *shell, endpoint);
            return;
        };
        #[cfg(any(fn64_runtime_rom, fn64_cpu_runtime))]
        {
            if play_start_field > 1 {
                let ((), pre_receipt) =
                    fn64_cpu_runtime::measure_cpu_run(|| run_paced(&mut *shell, endpoint));
                shell.play_pre_cpu_receipt = Some(pre_receipt);
                if shell
                    .play_script
                    .as_mut()
                    .is_some_and(|ps| ps.take_play_window_pause())
                {
                    let (start_canonical, start_batched_idle) =
                        snapshot_play_instruction_counters();
                    if let Some(ps) = shell.play_script.as_mut() {
                        ps.begin_play_window(start_canonical, start_batched_idle);
                    }
                    let ((), play_receipt) =
                        fn64_cpu_runtime::measure_cpu_run(|| run_paced(&mut *shell, endpoint));
                    shell.play_window_cpu_receipt = Some(play_receipt);
                }
            } else {
                let ((), play_receipt) =
                    fn64_cpu_runtime::measure_cpu_run(|| run_paced(&mut *shell, endpoint));
                shell.play_window_cpu_receipt = Some(play_receipt);
            }
        }
        #[cfg(not(any(fn64_runtime_rom, fn64_cpu_runtime)))]
        {
            let _ = play_start_field;
            run_paced(&mut *shell, endpoint);
            if shell
                .play_script
                .as_mut()
                .is_some_and(|ps| ps.take_play_window_pause())
            {
                if let Some(ps) = shell.play_script.as_mut() {
                    ps.begin_play_window(0, 0);
                }
                run_paced(&mut *shell, endpoint);
            }
        }
        let (end_canonical, end_batched_idle) = snapshot_play_instruction_counters();
        shell.play_end_canonical = end_canonical;
        shell.play_end_batched_idle = end_batched_idle;
    }

    /// The whole life of `fn64-emu`: boot every thread-local ABI owner, hand
    /// the window what it needs, pace the guest, and tear the ABI down on this
    /// same thread before its TLS drops -- by the guard when anything after
    /// boot panics.
    fn emulation_thread(
        knobs: crate::cli::Knobs,
        room_view: Option<Arc<fn64_net::room::RoomView>>,
        #[cfg(not(fn64_game_linked))] preloaded_rom: Option<PreloadedSourceRom>,
        mut endpoint: Endpoint,
    ) -> ExitReport {
        let (mut shell, mut abi) = Shell::boot_with_session(
            &knobs,
            false,
            endpoint.pad(),
            endpoint.mouse(),
            endpoint.port_mask(),
            endpoint.rumble(),
            endpoint.fast_forward(),
            endpoint.accessories(),
            room_view.as_deref(),
            #[cfg(not(fn64_game_linked))]
            preloaded_rom,
        );
        let ready = shell.ready_info(&knobs);
        // The only place the chords are announced to a player who never opens
        // a source file (see `intake::hotkey_hint`).
        println!("{}", crate::intake::hotkey_hint(&ready.screenshot_dir));
        endpoint.announce_ready(ready);
        run_play_script_paced(&mut *shell, &endpoint);
        #[cfg(not(fn64_game_linked))]
        if let Some(states) = &mut shell.save_states {
            states.finish();
        }
        shell.drain_final_reports(&endpoint);
        let path = shell.exit_path;
        prepare_clean_exit(&mut shell, path, &mut abi);
        ExitReport {
            exit_code: shell.exit_code,
            #[cfg(not(fn64_game_linked))]
            observed_plan_updated: shell.observed_plan_updated,
            guest_crash: shell.guest_crash.take(),
            perf_summary: shell.session_perf.summary(),
        }
    }

    #[derive(Debug)]
    enum PumpError {
        Netplay(NetplayError),
        GuestCrash(fn64_abi::GuestCrashReport),
    }

    impl From<NetplayError> for PumpError {
        fn from(error: NetplayError) -> Self {
            Self::Netplay(error)
        }
    }

    impl From<fn64_abi::GuestCrashReport> for PumpError {
        fn from(report: fn64_abi::GuestCrashReport) -> Self {
            Self::GuestCrash(report)
        }
    }

    /// Format a calm, player-facing Home notice when a game stops on a caught
    /// guest fault instead of panicking the desktop process.
    pub(crate) fn format_guest_crash_home_notice(
        title: &str,
        report: &fn64_abi::GuestCrashReport,
    ) -> String {
        let name = title.trim();
        let name = if name.is_empty() { "This game" } else { name };
        format!(
            "{name} stopped unexpectedly and returned to Home. Your library and saves are intact. ({})",
            report.export
        )
    }

    pub(super) fn run_linker_or_exit(
        target: crate::rom_linker::Target,
        roms_dir: &std::path::Path,
    ) -> ! {
        match crate::rom_linker::run_preboot_linker(target, roms_dir) {
            crate::rom_linker::LinkerOutcome::Linked(cached_path) => {
                let err = crate::relaunch::relaunch_process(Some(&cached_path));
                eprintln!(
                    "[fn64-shell] FATAL: ROM linked at {} but relaunch failed: {err}",
                    cached_path.display()
                );
                std::process::exit(1);
            }
            crate::rom_linker::LinkerOutcome::Quit => std::process::exit(0),
            crate::rom_linker::LinkerOutcome::Failed(msg) => {
                eprintln!("[fn64-shell] FATAL: {msg}");
                std::process::exit(1);
            }
        }
    }

    #[cfg(fn64_game_linked)]
    fn run_offline_video_export(
        knobs: &crate::cli::Knobs,
        bundle_path: &std::path::Path,
        output_path: &std::path::Path,
    ) -> Result<
        crate::flight_recorder::video::OfflineVideoReceipt,
        crate::flight_recorder::video::OfflineVideoError,
    > {
        let bundle = crate::flight_recorder::FlightRecorderBundle::read_json(bundle_path)?;
        let tv_type =
            crate::flight_recorder::video::parse_manifest_tv_type(&bundle.manifest.tv_type)?;
        let mut config = crate::flight_recorder::video::OfflineVideoConfig::from_output_path(
            output_path.to_path_buf(),
            tv_type,
        )?;
        config.stop_policy.max_total_fields = knobs.debug.export_video_max_fields;
        if let Some(bin) = knobs.debug.ffmpeg_bin.as_ref() {
            config.ffmpeg_bin = bin.clone();
        }
        let (audio_backend, audio_handle) =
            crate::flight_recorder::video::OfflineAudioCaptureBackend::new(tv_type);
        let (mut shell, mut abi, input_gate, input_handle) =
            Shell::boot_with_offline_flight(knobs, &bundle, audio_backend)?;
        config.overscan = shell.video.overscan;
        let timeline_result = {
            let shell_ref: &mut Shell = &mut shell;
            let rdram = shell_ref.rdram.bytes();
            let title_settings_slot = &mut shell_ref.title_settings;
            let video = &mut shell_ref.video;
            crate::flight_recorder::video::drive_offline_flight_replay(
                &bundle,
                rdram,
                &input_handle,
                &audio_handle,
                &config,
                |change| {
                    let title_settings = title_settings_slot.as_mut().ok_or_else(|| {
                        crate::flight_recorder::video::OfflineVideoError::InvalidSimulationChange {
                            key: change.setting_key.clone(),
                            value: change.value_repr.clone(),
                            reason: "no title settings registered for linked build".to_owned(),
                        }
                    })?;
                    let kind = title_settings
                        .entries()
                        .into_iter()
                        .find(|entry| entry.decl.key == change.setting_key)
                        .map(|entry| entry.decl.kind)
                        .ok_or_else(|| {
                            crate::flight_recorder::video::OfflineVideoError::InvalidSimulationChange {
                                key: change.setting_key.clone(),
                                value: change.value_repr.clone(),
                                reason: "unknown title setting key".to_owned(),
                            }
                        })?;
                    let val = crate::flight_recorder::video::parse_simulation_setting_value(
                        &change.setting_key,
                        kind,
                        &change.value_repr,
                    )?;
                    title_settings.set_and_apply(&change.setting_key, val, video, false);
                    Ok(())
                },
            )
        };
        drop(input_gate);
        prepare_clean_exit(&mut shell, "offline-video-export", &mut abi);
        let timeline = timeline_result?;
        crate::flight_recorder::video::encode_timeline_with_ffmpeg(&timeline, &config)
    }

    /// Play the first fields of `--rom` without a window, sound or input.
    #[cfg(not(fn64_game_linked))]
    pub fn try_start(knobs: &crate::cli::Knobs) {
        trial::run(knobs);
    }

    pub fn run(knobs: &crate::cli::Knobs) {
        #[cfg(fn64_game_linked)]
        if let Some(paths) = &knobs.field_replay {
            if let Err(error) = field_replay::run(knobs, paths) {
                eprintln!("[fn64-shell] field replay failed: {error}");
                std::process::exit(1);
            }
            return;
        }
        // Headless entrypoints stay single-threaded on the calling thread and
        // never build an event loop: there is no window to keep responsive.
        #[cfg(fn64_game_linked)]
        if let (Some(bundle_path), Some(output_path)) = (
            knobs.debug.replay_flight.as_deref(),
            knobs.debug.export_video.as_deref(),
        ) {
            match run_offline_video_export(knobs, bundle_path, output_path) {
                Ok(receipt) => {
                    println!(
                        "[fn64-offline-video] output={} container={} frames={} size={}x{} \
                         fps={} audio_rate={} audio_frames={} audio_dmas={} digests={} \
                         bytes={} video_sha256={} audio_sha256={} file_sha256={}",
                        receipt.output_path.display(),
                        receipt.container.extension(),
                        receipt.frame_count,
                        receipt.width,
                        receipt.height,
                        receipt.fps.ffmpeg_arg(),
                        receipt.audio_sample_rate_hz,
                        receipt.audio_frame_count,
                        receipt.audio_dma_segments,
                        receipt.verified_digest_checkpoints,
                        receipt.output_bytes,
                        receipt.video_frames_sha256_hex,
                        receipt.audio_pcm_sha256_hex,
                        receipt.output_file_sha256_hex,
                    );
                    return;
                }
                Err(error) => {
                    eprintln!("[fn64-shell] offline video export failed: {error}");
                    std::process::exit(1);
                }
            }
        }
        #[cfg(fn64_game_linked)]
        if let Some(directory) = knobs.diagnostics.linked_capture_dir.as_deref() {
            let (mut shell, mut abi) = Shell::boot(
                knobs,
                true,
                PadLatch::default(),
                ControllerPortMask::default(),
                RumbleLatch::default(),
            );
            let result = frame_capture::run(&mut shell, directory);
            prepare_clean_exit(&mut shell, "frame-capture", &mut abi);
            if let Err(error) = result {
                eprintln!("[fn64-shell] frame capture failed: {error}");
                std::process::exit(1);
            }
            return;
        }
        // Headless input-seam self-test: `--input-probe <KEY>` drives ONE
        // press through the exact PadState -> pad level -> controller path a
        // real keypress uses and asserts the game-facing state is non-neutral.
        if let Some(key) = knobs.diagnostics.input_probe.as_deref() {
            let (mut shell, mut abi) = Shell::boot(
                knobs,
                false,
                PadLatch::default(),
                ControllerPortMask::default(),
                RumbleLatch::default(),
            );
            let profile_paths = knobs.profile_paths();
            input_probe(&mut shell, key, profile_paths.config_dir());
            prepare_clean_exit(&mut shell, "input-probe", &mut abi);
            return;
        }

        // Do not choose a title for the player while the desktop library is pending (#439).
        if crate::library::launch_plan() == fn64_app::LaunchPlan::Library {
            eprintln!(
                "[fn64-shell] This build registers {} titles. The desktop library window \
                 is unavailable (#439). Use a single-title build.",
                crate::library::linked_title_registry().len()
            );
            std::process::exit(2);
        }

        let mut effective_knobs = knobs.clone();
        // When no explicit ROM is supplied (ROM-less launch), prefer a
        // verified cached copy in `<roms_dir>/<sha256>.z64` or open the
        // pre-boot ROM Linker strictly before `EmuSession::spawn` / `Shell::boot`.
        // Headless field captures and input probes above
        // deliberately require an explicit `--rom`.
        if effective_knobs.rom.is_none() {
            if let Some(manifest) = crate::title::LINKED_TITLE_MANIFEST.as_ref() {
                let profile_paths = effective_knobs.profile_paths();
                match fn64_rom_intake::find_verified_cached_rom(profile_paths.roms_dir(), manifest)
                {
                    Ok(Some(cached)) => {
                        println!(
                            "[fn64-shell] using verified cached ROM {}",
                            cached.display()
                        );
                        effective_knobs.rom = Some(cached);
                    }
                    Ok(None) => run_linker_or_exit(
                        crate::rom_linker::Target::Linked(manifest),
                        profile_paths.roms_dir(),
                    ),
                    Err(err) => {
                        eprintln!(
                            "[fn64-shell] cached ROM integrity check failed ({err}); opening ROM linker"
                        );
                        run_linker_or_exit(
                            crate::rom_linker::Target::Linked(manifest),
                            profile_paths.roms_dir(),
                        );
                    }
                }
            }
        }

        // Validate and ingest direct CLI ROM/ZIP inputs before creating the
        // GUI EventLoop so invalid archives exit cleanly on headless hosts.
        #[cfg(not(fn64_game_linked))]
        let preloaded_rom = if effective_knobs.mod_profile.is_none() {
            effective_knobs
                .rom
                .as_deref()
                .map(|rom_path| load_source_rom_or_exit(&effective_knobs, rom_path))
        } else {
            None
        };

        // Pre-validate `--play-script`, `--play-report`, `--fields`, and
        // `--play-pin-fields` BEFORE building the GUI EventLoop so invalid
        // scripts fail fast with exit code 2 on headless hosts.
        if let Some(ps) = effective_knobs.play_script.as_ref() {
            if let Some(report) = ps.report.as_deref() {
                if let Err(err) = crate::play_script::validate_report_path_distinct(
                    report,
                    effective_knobs.rom.as_deref(),
                    &ps.script,
                ) {
                    eprintln!("[fn64-shell] {err}");
                    std::process::exit(2);
                }
            }
            #[cfg(not(fn64_game_linked))]
            let raw_sha = preloaded_rom
                .as_ref()
                .and_then(|p| p.raw_file_sha256.as_deref());
            #[cfg(fn64_game_linked)]
            let raw_sha_owned = effective_knobs.rom.as_deref().and_then(|path| {
                use sha2::Digest as _;
                fn64_rom_intake::read_rom_file(path)
                    .ok()
                    .map(|raw| format!("{:x}", sha2::Sha256::digest(&raw)))
            });
            #[cfg(fn64_game_linked)]
            let raw_sha = raw_sha_owned.as_deref();
            match crate::play_script::PlayScript::load(&ps.script, raw_sha)
                .and_then(|script| {
                    script.resolve_run_plan(ps.fields, ps.play_window_start, &ps.pin_fields)
                })
            {
                Ok(_) => {}
                Err(err) => {
                    eprintln!(
                        "[fn64-shell] --play-script {} invalid: {err}",
                        ps.script.display()
                    );
                    std::process::exit(2);
                }
            }
        }

        #[cfg(not(fn64_game_linked))]
        let mut playing = crate::profile_state::play_begins(&effective_knobs);
        let event_loop = EventLoop::<SessionEvent>::with_user_event()
            .build()
            .expect("fn64-shell: failed to build winit event loop");
        let proxy = std::sync::Mutex::new(event_loop.create_proxy());
        let waker: Waker = Arc::new(move |event| {
            // A closed loop has nobody left to wake.
            let _ = proxy
                .lock()
                .expect("event-loop proxy poisoned")
                .send_event(event);
        });
        #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
        let checked_pads = effective_knobs.debug.record_flight.as_ref().map(|_| {
            let mut pads = crate::gamepad::Gamepads::new();
            pads.poll();
            if !recording::single_player(pads.connected_port_mask()) {
                eprintln!("Connect only one controller and try again.");
                // Recognized by record_play.py even when the log is redirected.
                std::process::exit(78);
            }
            pads
        });
        // RoomLink is the only source of online rules. Wait for the frozen
        // match view before the emulation thread constructs its offer.
        let room =
            effective_knobs
                .room_link
                .zip(effective_knobs.netplay)
                .map(|(address, config)| {
                    fn64_net::room::RoomLinkClient::connect_for_match(address, config.session())
                        .unwrap_or_else(|error| {
                            crate::runtime_log::error(
                                "netplay",
                                format!("room_link_connect_failed error={error}"),
                            );
                            eprintln!("[fn64-shell] cannot verify the room policy: {error}");
                            std::process::exit(1);
                        })
                });
        let (room, room_view) = room.unzip();
        let emu_knobs = effective_knobs.clone();
        let session = EmuSession::spawn(waker, move |endpoint| {
            emulation_thread(
                emu_knobs,
                room_view,
                #[cfg(not(fn64_game_linked))]
                preloaded_rom,
                endpoint,
            )
        })
        .unwrap_or_else(|error| panic!("fn64-shell: cannot spawn the fn64-emu thread: {error}"));
        let Some(ready) = session.wait_ready() else {
            // Boot ended before the window could open; surface its panic.
            match session.join() {
                Ok(report) => std::process::exit(report.exit_code.unwrap_or(1)),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        };
        #[cfg(not(fn64_game_linked))]
        if effective_knobs.patch.is_none()
            && effective_knobs.mod_profile.is_none()
            && effective_knobs.play_script.is_none()
        {
            if let Some(rom) = &effective_knobs.rom {
                if let Err(error) = crate::rom_shelf::remember(&effective_knobs.profile_paths(), rom) {
                    eprintln!("[fn64-shell] cannot record the recent ROM: {error}");
                }
            }
        }
        if let Some(note) = &effective_knobs.dynamic_note {
            // As a failure, so it stays long enough to read.
            ready.save_states.post(note.clone(), true);
        }
        let display_title = ready.title.clone();
        let mut app = WindowApp::new(
            session,
            ready,
            effective_knobs.settings,
            room,
            #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
            checked_pads,
        );
        app.fullscreen = effective_knobs.fullscreen;
        app.manage_saves = effective_knobs.home_action == crate::cli::HomeAction::ManageSaves;
        app.standalone = effective_knobs.standalone;
        #[cfg(not(fn64_game_linked))]
        if effective_knobs.memory_rules.is_none()
            && effective_knobs.play_script.is_none()
            && (!cfg!(feature = "play-recording") || effective_knobs.debug.record_flight.is_none())
        {
            if let Some(target) = crate::aot_manager::EffectiveRomSource::from_knobs(&effective_knobs)
            {
                let eligible = !matches!(
                    target,
                    crate::aot_manager::EffectiveRomSource::ModProfile { .. }
                ) || crate::aot_manager::effective_rom_identity(
                    &effective_knobs.profile_paths(),
                    &target,
                )
                .is_ok();
                if eligible {
                    let running = crate::native_program::running();
                    app.offer_native_build(&effective_knobs, target, running);
                }
            }
        }
        event_loop.set_control_flow(ControlFlow::Poll);
        if let Err(e) = event_loop.run_app(&mut app) {
            eprintln!("[fn64-shell] event loop error: {e}");
        }
        let report = app.finish();
        // Reprinted on exit: the log a user copies is its tail.
        println!(
            "{}",
            crate::stack::banner(&effective_knobs, Some(app.active_renderer()))
        );
        let emulation_code = report.as_ref().and_then(|report| report.exit_code);
        let guest_crash = report
            .as_ref()
            .and_then(|report| report.guest_crash.as_ref());
        let exit_code = emulation_code
            .filter(|&code| effective_knobs.netplay.is_some() && code != 0)
            .or_else(|| app.exit_code())
            .or(emulation_code)
            .unwrap_or(0);
        if let Some(crash) = guest_crash {
            let notice = format_guest_crash_home_notice(&display_title, crash);
            eprintln!("[fn64-shell] {notice}");
            let can_return = effective_knobs.is_players_own_game()
                && !effective_knobs.standalone
                && (!cfg!(fn64_game_linked) || crate::relaunch::has_explicit_home_exe());
            if can_return {
                #[cfg(not(fn64_game_linked))]
                drop(playing.take());
                let err = crate::relaunch::return_to_home(Some(&notice));
                eprintln!("[fn64-shell] FATAL: return to Home failed: {err}");
                std::process::exit(1);
            }
        }
        if app.restart_requested()
            && exit_code == 0
            && effective_knobs.netplay.is_none()
            && (!cfg!(feature = "play-recording") || effective_knobs.debug.record_flight.is_none())
        {
            #[cfg(not(fn64_game_linked))]
            drop(playing.take());
            let err = match app.next_rom() {
                Some(dropped) => crate::relaunch::start_players_game(dropped),
                None => crate::relaunch::relaunch_process(effective_knobs.rom.as_deref()),
            };
            eprintln!("[fn64-shell] FATAL: clean restart failed: {err}");
            std::process::exit(1);
        }
        if app.return_to_library_requested()
            && exit_code == 0
            && effective_knobs.can_return_to_home()
            && (!cfg!(fn64_game_linked) || crate::relaunch::has_explicit_home_exe())
        {
            #[cfg(not(fn64_game_linked))]
            {
                // Release `playing.lock` before starting background finishing or
                // reopening Home so neither sees this game as still running.
                drop(playing.take());
                if app.leaves_a_build() {
                    if let Err(error) = crate::finishing::start() {
                        eprintln!("[fn64-shell] cannot finish the native build: {error}");
                    }
                }
            }
            println!("[fn64-shell] returning to library.");
            use std::io::Write as _;
            let _ = std::io::stdout().flush();
            let _ = std::io::stderr().flush();
            let err = crate::relaunch::return_to_home(None);
            eprintln!("[fn64-shell] FATAL: return to Home failed: {err}");
            std::process::exit(1);
        }
        #[cfg(not(fn64_game_linked))]
        if exit_code == 0 && app.leaves_a_build() {
            // First, or the build would find this game still running.
            drop(playing.take());
            if let Err(error) = crate::finishing::start() {
                eprintln!("[fn64-shell] cannot finish the native build: {error}");
            }
        }
        if exit_code == 0 {
            println!("[fn64-shell] exited cleanly.");
        }
        use std::io::Write as _;
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        // Explicit, from ordinary Rust after the loop returned: fn64-emu is
        // joined and its teardown complete, so nothing is left to unwind.
        std::process::exit(exit_code);
    }

    /// Final reporting, then the ABI's terminal teardown.
    ///
    /// The one global `fn64_abi` executor holds a booted game's `GameThread`s,
    /// each wrapping a guest stack woven through linked generated code and
    /// non-unwind ABI frames. The terminal ABI operation detaches only the
    /// unfinished stacks that cannot be force-unwound, then ordinary Rust/TLS
    /// teardown remains available to window, audio, and renderer owners.
    ///
    /// Reporting here may panic (a trace that cannot be written is a loud
    /// failure); `abi` then completes the teardown while the panic unwinds.
    fn prepare_clean_exit(shell: &mut Shell, path: &'static str, abi: &mut AbiTeardown) {
        if shell.process_exit_prepared {
            return;
        }
        use std::io::Write as _;
        #[cfg(all(feature = "play-recording", not(fn64_game_linked)))]
        if shell.recording.is_some() {
            let reason = if fn64_abi::session_crash().is_some()
                || shell.exit_code.unwrap_or_default() != 0
                || matches!(path, "window-create-failed" | "window-session-dropped")
            {
                recording::End::Error
            } else {
                recording::End::Complete
            };
            shell.end_play(reason);
        }
        let final_geometry = shell.geometry_checkpoint();
        shell.geometry_heartbeat("final", &final_geometry, false, None);
        fn64_render_wgpu::PresentationGeometryControl::trace_flush();
        shell
            .audio_underrun_seq
            .mark_final_cut(std::time::Instant::now());
        if let (Some(health), Some((_, stream_hz))) =
            (fn64_abi::audio_stream_health(), fn64_abi::audio_rates())
        {
            println!("[fn64-audio-playback] phase=final swap={} callbacks={} underrun_sample_slots={} dropped_sample_slots={} stream_hz={stream_hz}",
                fn64_abi::vi_swap_count(), health.callbacks, health.underrun_sample_slots.get(), health.dropped_sample_slots.get());
        }
        // Stop the measurement at the last guest field. Formatting a long census can
        // outlast the device's remaining audio and introduce a teardown-only underrun.
        if let Some(ps) = shell.play_script.take() {
            let final_audio_health = fn64_abi::audio_stream_health();
            let audio_stream_hz = fn64_abi::audio_rates().map(|(_, stream)| stream);
            let outcome = if shell.guest_crash.is_some() || fn64_abi::session_crash().is_some() {
                "guest_crash"
            } else if ps.is_complete() {
                "completed"
            } else {
                "interrupted"
            };
            let (engine_mode, execution_lane) = match shell.play_execution_lane {
                crate::netplay::ExecutionLane::Dynamic => ("dynamic", "dynamic"),
                crate::netplay::ExecutionLane::NativeResident => ("native", "native-resident"),
                crate::netplay::ExecutionLane::NativeOverlays => ("native", "native-overlays"),
                crate::netplay::ExecutionLane::LinkedRust => ("native", "linked-rs"),
                crate::netplay::ExecutionLane::LinkedC => ("native", "linked-c"),
            };
            let widescreen = match shell.video.effective_widescreen_mode() {
                crate::video_config::WidescreenMode::Wide16x9 => "16:9",
                crate::video_config::WidescreenMode::Ultra21x9 => "21:9",
                crate::video_config::WidescreenMode::Classic => {
                    match crate::widescreen::requested_aspect() {
                        crate::video_config::CameraAspect::Widescreen => "16:9",
                        crate::video_config::CameraAspect::Ultrawide => "21:9",
                        crate::video_config::CameraAspect::Original => "classic",
                    }
                }
            };
            #[cfg(any(fn64_runtime_rom, fn64_cpu_runtime))]
            let native_share = {
                let (start_canonical, start_batched_idle) = ps.play_window_start_counters();
                crate::play_script::native_share_from_window_receipts(
                    ps.play_start_field(),
                    ps.fields_run(),
                    shell.play_end_canonical,
                    shell.play_end_batched_idle,
                    start_canonical,
                    start_batched_idle,
                    shell.play_pre_cpu_receipt.as_ref(),
                    shell.play_window_cpu_receipt.as_ref(),
                )
            };
            #[cfg(not(any(fn64_runtime_rom, fn64_cpu_runtime)))]
            let native_share = crate::play_script::NativeShareSummary {
                play_start_field: ps.play_start_field(),
                play_end_field: ps.fields_run(),
                ..Default::default()
            };
            let report = ps.build_report(
                outcome,
                shell.identity.id(),
                shell.active_renderer,
                engine_mode,
                execution_lane,
                shell.video.effective_scale_factor(),
                widescreen,
                native_share,
                shell.geometry_playback.refusal_reasons(),
                final_audio_health,
                audio_stream_hz,
            );
            println!(
                "[fn64-play-script] outcome={} fields={}/{} unique_presents={} visible_all={} \
                 mode={} backend={} scale={}x ws={} emu_p50={:.3}ms emu_p95={:.3}ms \
                 worst_fps={:.2} native_share={:.4} non_idle_native_share={:.4} \
                 hd_fields={} hd_sd_switches={} ws_fields={} \
                 audio_underrun_slots={} audio_active_underrun_slots={} \
                 audio_idle_silence_ms={:.3}",
                report.outcome,
                report.fields_run,
                report.target_fields,
                report.unique_presents,
                report.window_visible_all_seconds,
                report.engine_mode,
                report.gpu_backend,
                report.scale,
                report.widescreen,
                report.emulation_ms.p50,
                report.emulation_ms.p95,
                report.wall_ms.worst_second_fps,
                report.play_native_share,
                report.non_idle_native_share,
                report.hd_fields,
                report.hd_sd_switches,
                report.ws_fields,
                report.audio_underrun_slots,
                report.audio_active_underrun_slots,
                report.audio_idle_silence_ms,
            );
            if let Some(report_path) = ps.report_path() {
                if let Err(err) = report.write_json(report_path) {
                    eprintln!(
                        "[fn64-shell] FAILED to write play report {}: {err}",
                        report_path.display()
                    );
                    if shell.exit_code.is_none() {
                        shell.exit_code = Some(1);
                    }
                } else {
                    println!("[fn64-play-script] wrote report {}", report_path.display());
                }
            }
        }
        if let Some(output) = &shell.perf_report {
            if let Err(err) = shell.perf.save(
                output,
                &shell.identity,
                shell.active_renderer,
                shell.audio_enabled,
                &shell.video,
            ) {
                eprintln!("fn64-shell performance report: {err}");
            }
        }
        shell.pump_census.report_once(shell.active_renderer);
        if let Some(mut netplay) = shell.netplay.take() {
            netplay.shutdown(DisconnectReason::Finished);
            let stats = netplay.stats();
            let last_digest = netplay.last_local_digest().map_or_else(
                || "none".to_owned(),
                |digest| crate::netplay::hex(digest.as_bytes()),
            );
            eprintln!(
                "[fn64-netplay] role={:?} committed={} matched={} last_digest={last_digest} sent={} duplicates={} discarded={}",
                netplay.config().role(), netplay.committed_polls(), netplay.matched_polls(),
                stats.sent, stats.duplicates, stats.discarded,
            );
            if let Some(cost) = netplay.cost_report() {
                eprintln!("[fn64-netplay] {cost}");
            }
        }
        drop(shell.controller_replay.take());
        let stats = shell.present_cache.stats();
        println!(
            "[fn64-post-vi-cache] checks={} exact_matches={} suppressed={} surface_skips={}",
            stats.post_vi_checks,
            stats.post_vi_matches,
            stats.post_vi_suppressed,
            stats.skipped_presents
        );
        println!(
            "[fn64-present-cache] phase=final path={path} mode={} requests={} hits={} misses={} \
             successful_presents={} failed_presents={} invalidations={} \
             dependency_samples={} dependency_bytes={} logical_digest={:016x}",
            shell.present_cache_mode.name(),
            stats.requests,
            stats.hits,
            stats.misses,
            stats.successful_presents,
            stats.failed_presents,
            stats.invalidations,
            stats.dependency_samples,
            stats.dependency_bytes,
            stats.logical_digest,
        );
        if shell.device_timing_trace.is_enabled() {
            if let Some(receipt) = shell
                .device_timing_trace
                .write_once(&fn64_abi::copy_device_trace())
                .unwrap_or_else(|error| panic!("fn64-shell device timing trace: {error}"))
            {
                println!(
                    "[fn64-device-timing-trace] events={} bytes={} sha256={}",
                    receipt.events, receipt.bytes, receipt.sha256
                );
            }
        }
        let process_exit_guest_tasks = fn64_abi::take_process_exit_guest_task_observations();
        let incomplete_render_batch =
            fn64_abi::take_process_exit_render_batch_incomplete_observation();
        shell.drain_render_trace();
        shell.drain_vi_scanout_trace();
        let terminal_audio_probe = abi.stop();
        shell.drain_terminal_audio_trace(terminal_audio_probe);
        if let Some(report) = shell
            .audio_underrun_seq
            .report_once(shell.pump_census.wall_origin())
        {
            print!("{report}");
        }
        shell
            .presentation_trace
            .record_guest_tasks(process_exit_guest_tasks);
        if let Some(observation) = incomplete_render_batch {
            shell
                .presentation_trace
                .record_render_batch_incomplete(observation);
        }
        if let Some(receipt) = shell
            .presentation_trace
            .seal_once()
            .unwrap_or_else(|error| panic!("fn64-shell presentation trace: {error}"))
        {
            println!(
                "[fn64-presentation-trace] records={} bytes={} sha256={}",
                receipt.records, receipt.bytes, receipt.sha256
            );
        }
        #[cfg(not(fn64_game_linked))]
        if let Some(store_dir) = shell.observed_store_dir.take() {
            let clean_exit = !std::thread::panicking()
                && fn64_abi::session_crash().is_none()
                && shell.exit_code.unwrap_or(0) == 0
                && !matches!(path, "window-create-failed" | "window-session-dropped");
            if clean_exit {
                match fn64_session::flush_observed_code_to_store(&store_dir, shell.identity.id()) {
                    Ok(Some(report)) => {
                        shell.observed_plan_updated = report.plan_changed;
                        println!(
                            "[fn64-shell] observed code flushed: pages_in_plan={} plan_changed={}",
                            report.pages_in_plan, report.plan_changed
                        );
                    }
                    Ok(None) => {}
                    Err(error) => {
                        eprintln!("[fn64-shell] cannot save observed code profile: {error}");
                    }
                }
            } else {
                fn64_session::disable_observed_code_recording();
            }
        }
        let (exit, flush_err) = abi.seal();
        let left_un_detached = exit.threads - exit.detached_coroutines;
        println!(
            "[fn64-exit-diagnostic] path={path} threads={} detached={} left_un_detached={left_un_detached}",
            exit.threads, exit.detached_coroutines,
        );
        shell.process_exit_prepared = true;
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        if let Some(err) = flush_err {
            eprintln!(
                "[fn64-shell] FATAL: exiting non-zero because final save flush failed: {err}"
            );
            let _ = std::io::stderr().flush();
            std::process::exit(1);
        }
    }

    /// Drive the keyboard->controller path once, headlessly, and report what
    /// reached `fn64_abi`. Proves the seam without a physical keyboard.
    fn input_probe(
        shell: &mut Shell,
        key_name: &str,
        config_dir_override: Option<&std::path::Path>,
    ) {
        let Some(code) = crate::input_map::key_from_name(key_name) else {
            eprintln!(
                "[fn64-shell] FN64_INPUT_PROBE={key_name:?}: unknown key name (try Enter, X, Z, \
                 ArrowUp, KeyW, ...)"
            );
            return;
        };
        println!("[fn64-shell] INPUT PROBE: simulating key-down {code:?}");
        let mut pad = PadState::new();
        let changed = pad.apply(&InputConfig::load_in(config_dir_override), code, true);
        let (buttons, sx, sy) = pad.resolve();
        // The window publishes this level after every input event; each
        // pump step feeds it to the controller.
        shell.pad_latch.store((buttons, sx, sy));
        fn64_abi::set_controller_state(0, buttons, sx, sy);
        println!(
            "[fn64-shell] INPUT PROBE: pad changed={changed}, pushed to fn64_abi port 0: \
             buttons={buttons:#06x} stick=({sx},{sy})"
        );
        assert!(
            changed && (buttons != 0 || sx != 0 || sy != 0),
            "input probe produced a neutral pad -- key mapping did not reach a button/stick bit"
        );
        // Step a few frames with the input held to show the game runs with it
        // applied (not a hang), then stop.
        let before = fn64_abi::device_trace_summary().vi_interrupts;
        for _ in 0..3 {
            let _ = shell.pump_one_frame();
            if fn64_abi::next_vi_deadline().is_none() {
                println!("[fn64-shell] INPUT PROBE: beam stopped");
            }
        }
        let edges = fn64_abi::device_trace_summary().vi_interrupts - before;
        println!("[fn64-shell] INPUT PROBE: {edges} VI interrupts");
        println!(
            "[fn64-shell] INPUT PROBE OK: keyboard->controller reached fn64_abi and the game \
             stepped {} VI swaps with input held.",
            fn64_abi::vi_swap_count()
        );
    }

    /// Lock-free host audio drain/flush control for local offline fast-forward.
    /// Never alters guest AI DMA registers or emulation determinism.
    #[derive(Clone, Debug, Default)]
    struct FastForwardAudioControl {
        active: std::sync::Arc<std::sync::atomic::AtomicBool>,
        flush_pending: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl FastForwardAudioControl {
        fn set_active(&self, active: bool) {
            self.active
                .store(active, std::sync::atomic::Ordering::Release);
            self.flush_pending
                .store(true, std::sync::atomic::Ordering::Release);
        }

        fn is_active(&self) -> bool {
            self.active.load(std::sync::atomic::Ordering::Acquire)
        }

        fn take_flush_pending(&self) -> bool {
            self.flush_pending
                .swap(false, std::sync::atomic::Ordering::AcqRel)
        }
    }

    /// Wraps the host `AudioBackend` so fast-forward drops intermediate host PCM
    /// cleanly and restarts the host audio timeline/ring on both entry and
    /// release without modifying guest AI DMA state or violating `CpalBackend`'s
    /// `queue_dma -> notify_dma_started` presentation-marker and stream-start
    /// invariants.
    struct FastForwardAudioBackend<B> {
        inner: B,
        control: FastForwardAudioControl,
        metrics: Option<Arc<crate::play_script::AudioPlayMetrics>>,
        /// `AiDmaId`s admitted to `inner.queue_dma` since the last
        /// `inner.restart_timeline()`. Any `notify_dma_started` whose id is
        /// absent here belonged to a DMA dropped during fast-forward or cleared
        /// by `restart_timeline()` and must be suppressed instead of panicking
        /// `CpalBackend`'s presentation marker or stream-start gate.
        admitted_dmas: std::collections::BTreeSet<fn64_runtime::AiDmaId>,
        last_forwarded_start: Option<fn64_runtime::AiDmaId>,
        /// Mirrors `CpalBackend`'s `HostStreamStartGate::Waiting` state (which
        /// holds at most the 2 hardware AI FIFO slots before stream start).
        inner_waiting_for_start: bool,
    }

    impl<B: fn64_audio::AudioBackend> FastForwardAudioBackend<B> {
        fn new(inner: B, control: FastForwardAudioControl) -> Self {
            Self {
                inner,
                control,
                metrics: None,
                admitted_dmas: std::collections::BTreeSet::new(),
                last_forwarded_start: None,
                inner_waiting_for_start: true,
            }
        }

        fn with_play_metrics(
            mut self,
            metrics: Option<Arc<crate::play_script::AudioPlayMetrics>>,
        ) -> Self {
            self.metrics = metrics;
            self
        }

        fn restart_inner_timeline(&mut self) {
            self.inner.restart_timeline();
            if let Some(m) = &self.metrics {
                m.on_restart_timeline();
            }
            self.admitted_dmas.clear();
            self.last_forwarded_start = None;
            self.inner_waiting_for_start = true;
        }
    }

    impl<B: fn64_audio::AudioBackend> fn64_audio::AudioBackend for FastForwardAudioBackend<B> {
        fn create(&mut self, cfg: &fn64_audio::AudioConfig) -> Result<(), fn64_audio::AudioError> {
            self.admitted_dmas.clear();
            self.last_forwarded_start = None;
            self.inner_waiting_for_start = true;
            if let Some(m) = &self.metrics {
                m.on_create(cfg.sample_rate_hz.get(), cfg.channels.get());
            }
            self.inner.create(cfg)
        }

        fn queue_samples(
            &mut self,
            pcm: fn64_audio::GuestPcm16<'_>,
        ) -> Result<(), fn64_audio::AudioError> {
            if self.control.take_flush_pending() {
                self.restart_inner_timeline();
            }
            if self.control.is_active() {
                return Ok(());
            }
            self.inner.queue_samples(pcm)?;
            if let Some(m) = &self.metrics {
                m.on_active_audio();
            }
            Ok(())
        }

        fn queue_dma(
            &mut self,
            id: fn64_runtime::AiDmaId,
            pcm: fn64_audio::GuestPcm16<'_>,
        ) -> Result<(), fn64_audio::AudioError> {
            if self.control.take_flush_pending() {
                self.restart_inner_timeline();
            }
            if self.control.is_active() {
                return Ok(());
            }
            // Hardware AI FIFO holds at most 2 queued DMAs before stream start;
            // if an earlier queued DMA never started (e.g. retimed/replaced),
            // reset the waiting start gate cleanly before admitting a third.
            if self.inner_waiting_for_start && self.admitted_dmas.len() >= 2 {
                self.restart_inner_timeline();
            }
            self.inner.queue_dma(id, pcm)?;
            if let Some(m) = &self.metrics {
                m.on_active_audio();
            }
            self.admitted_dmas.insert(id);
            Ok(())
        }

        fn queue_idle_silence(&mut self, guest_frames: usize) -> Result<(), fn64_audio::AudioError> {
            if self.control.take_flush_pending() {
                self.restart_inner_timeline();
            }
            if self.control.is_active() || self.inner_waiting_for_start {
                return Ok(());
            }
            self.inner.queue_idle_silence(guest_frames)?;
            if let Some(m) = &self.metrics {
                m.on_idle_silence(guest_frames);
            }
            Ok(())
        }

        fn notify_dma_started(
            &mut self,
            start: fn64_runtime::AiDmaStart,
        ) -> Result<(), fn64_audio::AudioError> {
            if self.control.take_flush_pending() {
                self.restart_inner_timeline();
            }
            if self.control.is_active() {
                return Ok(());
            }
            // Suppress starts for DMAs dropped during fast-forward or wiped by
            // `restart_timeline()`, and preserve strict monotonicity required
            // by `HostStreamStartGate::notify_dma_started`.
            if !self.admitted_dmas.contains(&start.id)
                || self
                    .last_forwarded_start
                    .is_some_and(|prior| start.id <= prior)
            {
                return Ok(());
            }
            self.inner.notify_dma_started(start)?;
            if let Some(m) = &self.metrics {
                m.on_dma_started();
            }
            self.inner_waiting_for_start = false;
            self.last_forwarded_start = Some(start.id);
            self.admitted_dmas.retain(|&queued| queued > start.id);
            Ok(())
        }

        fn notify_dma_retimed(&mut self, id: fn64_runtime::AiDmaId) {
            if self.control.is_active() {
                return;
            }
            self.inner.notify_dma_retimed(id);
        }

        fn restart_timeline(&mut self) {
            self.restart_inner_timeline();
        }

        fn sync_landmark(&self) -> Option<fn64_audio::AudioSyncLandmark> {
            self.inner.sync_landmark()
        }

        fn presentation_state(&self) -> Option<fn64_audio::AudioPresentationState> {
            self.inner.presentation_state()
        }

        fn stream_start_landmark(&self) -> Option<fn64_audio::AudioStreamStartLandmark> {
            self.inner.stream_start_landmark()
        }

        fn frames_remaining(&self) -> Result<fn64_audio::HostFrameCount, fn64_audio::AudioError> {
            self.inner.frames_remaining()
        }

        fn set_frequency(&mut self, sample_rate_hz: fn64_audio::GuestSampleRateHz) {
            if let Some(m) = &self.metrics {
                m.on_set_frequency(sample_rate_hz.get());
            }
            self.inner.set_frequency(sample_rate_hz);
        }

        fn set_sample_period(&mut self, period: fn64_runtime::device::AiSamplePeriod) {
            if let Some(m) = &self.metrics {
                m.on_set_sample_period(period);
            }
            self.inner.set_sample_period(period);
        }

        fn stream_rate_hz(&self) -> Option<fn64_audio::HostSampleRateHz> {
            self.inner.stream_rate_hz()
        }

        fn current_dma_bytes_remaining(&self) -> Option<fn64_audio::GuestDmaByteCount> {
            self.inner.current_dma_bytes_remaining()
        }

        fn stream_health(&self) -> Option<fn64_audio::AudioStreamHealth> {
            self.inner.stream_health()
        }

        fn set_host_execution_phase(
            &self,
            phase: fn64_audio::HostExecutionPhase,
        ) -> Option<fn64_audio::HostExecutionPhase> {
            self.inner.set_host_execution_phase(phase)
        }

        fn host_execution_probe_enabled(&self) -> bool {
            self.inner.host_execution_probe_enabled()
        }

        fn drain_underrun_observations(
            &self,
            output: &mut Vec<fn64_audio::AudioUnderrunObservation>,
        ) -> u64 {
            self.inner.drain_underrun_observations(output)
        }

        fn drain_buffer_observations(
            &self,
            output: &mut Vec<fn64_audio::AudioBufferObservation>,
        ) -> u64 {
            self.inner.drain_buffer_observations(output)
        }

        fn buffer_probe(&self) -> Option<fn64_audio::AudioBufferProbe> {
            self.inner.buffer_probe()
        }

        fn host_execution_probe(&self) -> Option<fn64_audio::HostExecutionProbe> {
            self.inner.host_execution_probe()
        }
    }

    #[cfg(test)]
    mod fast_forward_audio_tests {
        use super::{FastForwardAudioBackend, FastForwardAudioControl};
        use fn64_audio::{AudioBackend, AudioConfig, AudioError, GuestPcm16, GuestSampleRateHz, HostFrameCount};

        #[derive(Default)]
        struct FakeAudio {
            queued_batches: usize,
            restarts: usize,
        }

        impl AudioBackend for FakeAudio {
            fn create(&mut self, _: &AudioConfig) -> Result<(), AudioError> {
                Ok(())
            }
            fn queue_samples(&mut self, _: GuestPcm16<'_>) -> Result<(), AudioError> {
                self.queued_batches += 1;
                Ok(())
            }
            fn restart_timeline(&mut self) {
                self.restarts += 1;
            }
            fn frames_remaining(&self) -> Result<HostFrameCount, AudioError> {
                Ok(HostFrameCount::ZERO)
            }
            fn set_frequency(&mut self, _: GuestSampleRateHz) {}
        }

        #[test]
        fn f7_fast_forward_audio_drains_during_ff_and_restarts_cleanly_on_release() {
            let control = FastForwardAudioControl::default();
            let mut backend = FastForwardAudioBackend::new(FakeAudio::default(), control.clone());
            let samples = [0i16; 8];
            let pcm = GuestPcm16::new(&samples, fn64_audio::ChannelCount::STEREO);

            // Normal playback queues PCM directly with zero restarts.
            backend.queue_samples(pcm).unwrap();
            assert_eq!(backend.inner.queued_batches, 1);
            assert_eq!(backend.inner.restarts, 0);

            // Entering fast-forward restarts the host ring once and drops PCM cleanly.
            control.set_active(true);
            backend.queue_samples(pcm).unwrap();
            backend.queue_samples(pcm).unwrap();
            assert_eq!(backend.inner.queued_batches, 1);
            assert_eq!(backend.inner.restarts, 1);

            // Releasing fast-forward flushes stale ring state before queueing fresh PCM.
            control.set_active(false);
            backend.queue_samples(pcm).unwrap();
            assert_eq!(backend.inner.queued_batches, 2);
            assert_eq!(backend.inner.restarts, 2);
        }

        /// Enforces the exact `CpalBackend` presentation-marker + stream-start
        /// gate assertions (`fn64-audio/src/lib.rs:1487,1776`):
        /// 1. `notify_dma_started` panics if `id` was not admitted via `queue_dma`
        ///    (presentation-marker queue admission).
        /// 2. `notify_dma_started` panics if `id` is not strictly monotonic since
        ///    the last `restart_timeline()`.
        /// 3. While `waiting`, `notify_dma_started` panics if `id` is not in the
        ///    2-slot `queued_before_start` FIFO, and `queue_dma` panics if > 2
        ///    DMAs are queued before start.
        struct CpalContractAudio {
            presentation_slots: [u64; 64],
            waiting: bool,
            queued_before_start: [Option<fn64_runtime::AiDmaId>; 2],
            last_started: Option<fn64_runtime::AiDmaId>,
            restarts: usize,
            started_ids: Vec<u64>,
        }

        impl Default for CpalContractAudio {
            fn default() -> Self {
                Self {
                    presentation_slots: [0; 64],
                    waiting: true,
                    queued_before_start: [None, None],
                    last_started: None,
                    restarts: 0,
                    started_ids: Vec::new(),
                }
            }
        }

        impl AudioBackend for CpalContractAudio {
            fn create(&mut self, _: &AudioConfig) -> Result<(), AudioError> {
                *self = Self::default();
                Ok(())
            }
            fn queue_samples(&mut self, _: GuestPcm16<'_>) -> Result<(), AudioError> {
                Ok(())
            }
            fn queue_dma(
                &mut self,
                id: fn64_runtime::AiDmaId,
                _: GuestPcm16<'_>,
            ) -> Result<(), AudioError> {
                self.presentation_slots[(id.get() as usize) & 63] = id.get();
                if self.waiting {
                    let slot = self
                        .queued_before_start
                        .iter_mut()
                        .find(|s| s.is_none())
                        .expect("host audio startup cannot queue more than the hardware AI FIFO");
                    *slot = Some(id);
                }
                Ok(())
            }
            fn notify_dma_started(
                &mut self,
                start: fn64_runtime::AiDmaStart,
            ) -> Result<(), AudioError> {
                assert!(
                    self.last_started.is_none_or(|prior| start.id > prior),
                    "host audio start notifications must have unique monotonic DMA identities"
                );
                self.last_started = Some(start.id);
                if self.waiting {
                    assert!(
                        self.queued_before_start.contains(&Some(start.id)),
                        "active AI DMA {} has no queued host payload",
                        start.id.get()
                    );
                    self.waiting = false;
                }
                assert_eq!(
                    self.presentation_slots[(start.id.get() as usize) & 63],
                    start.id.get(),
                    "AI DMA start must follow presentation-marker queue admission"
                );
                self.started_ids.push(start.id.get());
                Ok(())
            }
            fn restart_timeline(&mut self) {
                self.waiting = true;
                self.queued_before_start = [None, None];
                self.last_started = None;
                self.restarts += 1;
            }
            fn frames_remaining(&self) -> Result<HostFrameCount, AudioError> {
                Ok(HostFrameCount::ZERO)
            }
            fn set_frequency(&mut self, _: GuestSampleRateHz) {}
        }

        fn dma_start(id: u64, cycle: u64) -> fn64_runtime::AiDmaStart {
            fn64_runtime::AiDmaStart {
                id: fn64_runtime::AiDmaId::new(id),
                request: fn64_runtime::AiDmaRequest {
                    dram_addr: fn64_runtime::RdramAddr::from_offset(0x1000),
                    len: 1024,
                    sample_rate_hz: 32_000,
                },
                started_at: fn64_runtime::EmulatedInstant::new(cycle),
                dacrate: 1500,
            }
        }

        #[test]
        fn f7_fast_forward_release_preserves_cpal_double_buffered_ai_dma_markers() {
            let control = FastForwardAudioControl::default();
            let mut backend =
                FastForwardAudioBackend::new(CpalContractAudio::default(), control.clone());
            let samples = [0i16; 8];
            let pcm = GuestPcm16::new(&samples, fn64_audio::ChannelCount::STEREO);
            let id = fn64_runtime::AiDmaId::new;

            // Normal double-buffered playback: DMA 1 starts while DMA 2 is queued-not-started.
            backend.queue_dma(id(1), pcm).unwrap();
            backend.queue_dma(id(2), pcm).unwrap();
            backend.notify_dma_started(dma_start(1, 1000)).unwrap();
            assert_eq!(backend.inner.started_ids, [1]);

            // Enter fast-forward while DMA 2 is still queued-not-started; DMA 2 starts and
            // DMAs 3 & 4 are queued during fast-forward (all dropped on host).
            control.set_active(true);
            backend.notify_dma_started(dma_start(2, 2000)).unwrap();
            backend.queue_dma(id(3), pcm).unwrap();
            backend.notify_dma_started(dma_start(3, 3000)).unwrap();
            backend.queue_dma(id(4), pcm).unwrap();
            assert_eq!(backend.inner.started_ids, [1]);
            assert_eq!(backend.inner.restarts, 1);

            // Release fast-forward: previously-dropped DMA 4 now starts on the guest!
            // Without tracking admitted DMAs, forwarding notify_dma_started(4) would panic
            // CpalBackend ("active AI DMA 4 has no queued host payload" / presentation marker).
            control.set_active(false);
            backend.notify_dma_started(dma_start(4, 4000)).unwrap();
            assert_eq!(backend.inner.restarts, 2);
            assert_eq!(backend.inner.started_ids, [1]);

            // Post-release double-buffered DMAs 5 and 6 queue and start cleanly with zero panic.
            backend.queue_dma(id(5), pcm).unwrap();
            backend.queue_dma(id(6), pcm).unwrap();
            backend.notify_dma_started(dma_start(5, 5000)).unwrap();
            backend.notify_dma_started(dma_start(6, 6000)).unwrap();
            assert_eq!(backend.inner.started_ids, [1, 5, 6]);
        }

        #[test]
        fn play_audio_metrics_tracks_active_dmas_and_idle_silence_through_backend_wrapper() {
            let control = FastForwardAudioControl::default();
            let metrics = std::sync::Arc::new(crate::play_script::AudioPlayMetrics::default());
            let mut backend = FastForwardAudioBackend::new(CpalContractAudio::default(), control)
                .with_play_metrics(Some(metrics.clone()));
            backend.create(&AudioConfig::new(32_000, 2)).unwrap();
            assert!(!metrics.ever_activated());

            let samples = [0i16; 8];
            let pcm = GuestPcm16::new(&samples, fn64_audio::ChannelCount::STEREO);
            let id = fn64_runtime::AiDmaId::new;
            // Idle silence before first DMA start is suppressed by inner_waiting_for_start.
            backend.queue_idle_silence(320).unwrap();
            assert_eq!(metrics.idle_silence_frames(), 0);

            backend.queue_dma(id(1), pcm).unwrap();
            backend.notify_dma_started(dma_start(1, 1000)).unwrap();
            assert!(metrics.ever_activated());
            assert!(!metrics.in_idle_gap());
            assert!(metrics.active_dma_events() >= 2);

            // After DMA starts, AI-idle silence accumulates exact duration at 32 kHz (16000 frames = 500ms).
            backend.queue_idle_silence(16_000).unwrap();
            assert!(metrics.in_idle_gap());
            assert_eq!(metrics.idle_silence_frames(), 16_000);
            assert_eq!(metrics.idle_silence_ns(), 500_000_000);

            // Next active DMA leaves the idle gap cleanly.
            backend.queue_dma(id(2), pcm).unwrap();
            assert!(!metrics.in_idle_gap());
        }
    }

    /// Register the cpal output stream as the audio backend. A create()
    /// failure (no device, headless CI) is logged, not fatal -- the game
    /// still runs and presents; only sound is unavailable. The negotiated
    /// host rate is telemetry; VI remains paced by the wall-time retrace.
    fn wire_audio(
        enabled: bool,
        rdram_len: usize,
        host_trace_enabled: bool,
        underrun_seq_enabled: bool,
        play_script_active: bool,
        saved_audio: &crate::audio_config::AudioConfig,
    ) -> (
        Option<fn64_audio::AudioPresentationControls>,
        Option<FastForwardAudioControl>,
        Option<Arc<crate::play_script::AudioPlayMetrics>>,
    ) {
        if !enabled {
            crate::runtime_log::info("audio", "audio_disabled reason=no_audio_flag");
            println!("[fn64-shell] --no-audio -- audio output disabled");
            return (None, None, None);
        }
        use fn64_audio::{AudioBackend as _, AudioConfig, CpalBackend};
        // Request the guest's own rate; `CpalBackend::create` negotiates
        // with the device itself (falling back to the device-default rate
        // plus producer-side linear resampling), and `osAiSetFrequency`
        // keeps the ratio tracking the game afterward. The old ladder here
        // tried 48 kHz FIRST: on hosts that accept it, the stream then
        // drained 1.5x faster than the N64's 32 kHz production, the ring
        // chronically starved, and the callback's zero-fill was audible as
        // loud static (worse when backgrounded, as App Nap throttles the
        // producer further).
        const N64_BOOT_AI_RATE_HZ: u32 = 32_000;
        let mut backend = CpalBackend::new();
        let controls = backend.presentation_controls();
        saved_audio.apply_to(&controls, true);
        if host_trace_enabled || underrun_seq_enabled || play_script_active {
            backend.install_host_execution_probe(fn64_audio::HostExecutionProbe::new());
        }
        if host_trace_enabled {
            backend.install_buffer_probe(fn64_audio::AudioBufferProbe::new());
        }
        match backend
            .create(&AudioConfig::new(N64_BOOT_AI_RATE_HZ, 2))
            .and_then(|()| backend.preactivate_host_stream())
        {
            Ok(()) => {
                let stream_rate = backend
                    .stream_rate_hz()
                    .unwrap_or_else(|| fn64_audio::HostSampleRateHz::new(N64_BOOT_AI_RATE_HZ));
                let ff_audio = FastForwardAudioControl::default();
                let play_metrics = play_script_active.then(|| {
                    let metrics = Arc::new(crate::play_script::AudioPlayMetrics::default());
                    metrics.on_create(N64_BOOT_AI_RATE_HZ, 2);
                    metrics
                });
                let wrapped = FastForwardAudioBackend::new(backend, ff_audio.clone())
                    .with_play_metrics(play_metrics.clone());
                fn64_abi::set_audio_backend(Box::new(wrapped), rdram_len);
                let mute_note = if saved_audio.muted {
                    " [MUTED by saved audio config]"
                } else {
                    ""
                };
                crate::runtime_log::info(
                    "audio",
                    format!(
                        "audio_init_ok backend=cpal guest_hz={N64_BOOT_AI_RATE_HZ} stream_hz={stream_rate} muted={}",
                        saved_audio.muted
                    ),
                );
                println!(
                    "[fn64-shell] audio output wired and host stream preactivated (cpal, guest \
                     {N64_BOOT_AI_RATE_HZ} Hz -> stream {stream_rate} Hz stereo, volume {:.0}%){mute_note}",
                    saved_audio.master_volume * 100.0
                );
                (Some(controls), Some(ff_audio), play_metrics)
            }
            Err(e) => {
                crate::runtime_log::warn(
                    "audio",
                    format!("audio_init_fallback_silent error={e}"),
                );
                eprintln!(
                    "[fn64-shell] audio output unavailable ({e}) -- continuing SILENT \
                     (window/input unaffected). Set FN64_NO_AUDIO to silence this."
                );
                (None, None, None)
            }
        }
    }

    fn configure_audio_tasks() {
        fn64_abi::set_audio_task_lle_accuracy();
        println!("[fn64-shell] registered audio task policy: live-IMEM LLE accuracy");
    }

    #[cfg(fn64_cpu_runtime)]
    /// Wire the `rs`-lane host lookup and residency callbacks, boot thread 0
    /// from the verified `BootContext`, and publish any cold-verified guest
    /// running-thread global before the first scheduler step.
    ///
    /// # Safety
    /// `rdram_ptr..rdram_ptr + rdram_len` must remain exclusively valid for the
    /// lifetime of every coroutine spawned into this ABI session (until terminal
    /// exit or [`fn64_abi::teardown_and_reset_session`]).
    pub(super) unsafe fn boot_rs_session(
        rdram_ptr: *mut u8,
        rdram_len: usize,
        boot_context: fn64_cpu_runtime::BootContext,
    ) {
        let resolver: fn64_cpu_runtime::HostLookup = crate::host_lookup::recompiled_or_host_lookup;
        #[cfg(fn64_widescreen_profile)]
        let resolver = if crate::widescreen::profile_id().is_some() {
            crate::game_profile_lookup
        } else {
            resolver
        };
        fn64_cpu_runtime::set_host_lookup(Some(resolver));
        // Overlay banks share a VRAM window, so the emitted dispatcher cannot
        // resolve a collided vram from its table alone. This is the seam it
        // asks; the registry behind it is already maintained from the guest's
        // own PI DMA (`fn64_abi::note_dma_overlay_load`).
        fn64_cpu_runtime::set_host_section_resident(Some(fn64_abi::is_section_loaded));
        println!(
            "[fn64-shell] FN64_RECOMP=rs: linked game-recompiled crate + host-first \
             recompiled adapters active"
        );
        unsafe {
            fn64_abi::recompiled::boot_thread0_with_boot_context(
                rdram_ptr,
                rdram_len,
                recompiled::lookup,
                boot_context,
                0,
                crate::SHELL_BOOT_THREAD_PRIORITY,
            );
        }
        #[cfg(fn64_cold_host_lookup)]
        if let Some(global) = crate::host_lookup::GUEST_RUNNING_THREAD_GLOBAL {
            fn64_abi::set_guest_running_thread_global(global.vram());
        }
        // Interactive playback runs indefinitely without exporting
        // certification receipts: disable unbounded history/evidence rings
        // while keeping all runtime safety traps active.
        fn64_abi::recompiled::set_function_execution_destination_history_enabled(false);
        fn64_abi::recompiled::set_block_host_boundary_history_enabled(false);
        fn64_abi::recompiled::set_executable_mutation_journal_evidence_enabled(false);
    }

    #[cfg(test)]
    #[test]
    fn mod_profile_excludes_early_app_identity_export_and_debug_flight_recorder() {
        use clap::Parser as _;
        let knobs = crate::cli::Knobs::resolve(
            crate::cli::Cli::parse_from([
                "fn64",
                "--rom",
                "/tmp/base.z64",
                "--mod-profile",
                "/tmp/profile.toml",
                "--export-app-identity",
                "/tmp/out.json",
            ]),
            None,
            |_| None,
        );
        // Must trigger early launch-mode check BEFORE app_identity::export runs.
        assert!(crate::should_check_launch_mode_early(&knobs));
        assert_eq!(
            knobs.check_launch_mode(),
            Err(crate::cli::LaunchConflict::ModProfileWith(
                "--export-app-identity"
            ))
        );

        let mut debug_knobs = crate::cli::Knobs::default();
        debug_knobs.debug.ui = true;
        assert!(should_init_flight_recorder(&debug_knobs, false));
        assert!(
            !should_init_flight_recorder(&debug_knobs, true),
            "profiled --debug-ui session must not initialize legacy flight recorder"
        );
        assert!(allows_debug_flight_command(
            false,
            &crate::overlay::DebugCommand::ExportBugReportBundle
        ));
        assert!(!allows_debug_flight_command(
            true,
            &crate::overlay::DebugCommand::ExportBugReportBundle
        ));
        assert!(!allows_debug_flight_command(
            true,
            &crate::overlay::DebugCommand::ToggleFlightRecording
        ));
        assert!(allows_debug_flight_command(
            true,
            &crate::overlay::DebugCommand::ToggleTextureDump
        ));
    }
}

#[cfg(all(test, fn64_cpu_runtime))]
mod cold_running_thread_tests {
    use fn64_runtime::{RdramAddr, RdramPtr, RdramViewMut};

    const RUNNING_THREAD_OFFSET: u32 = 0x0180;
    const FIRST_READ_OFFSET: u32 = 0x0188;
    const CHILD_PRI_OFFSET: u32 = 0x018c;
    const KSEG1_READ_OFFSET: u32 = 0x0190;
    #[cfg(fn64_cold_host_lookup)]
    const CHILD_HANDLE_VRAM: u32 = 0x8000_0300;
    const CHILD_THREAD_ID: u32 = 7;
    const CHILD_PRIORITY: u32 = 20;
    const SENTINEL: u32 = 0x1bad_cafe;

    fn exercise_synthetic_boot_rs_session(
        expected_global_offset: Option<u32>,
        expected_child_read: u32,
    ) {
        let knobs = crate::cli::Knobs::resolve_with_os_env(
            crate::cli::Cli::default(),
            None,
            crate::cli::process_env,
            crate::cli::process_env_os,
        );
        let rom_path = knobs.rom.expect("synthetic test requires ROM");
        let bc_path = knobs
            .boot_context
            .expect("synthetic test requires boot context");
        let rom_bytes = fn64_rom_intake::ingest_rom_file(&rom_path)
            .expect("ingest synthetic ROM")
            .bytes;
        let bc_bytes = std::fs::read(&bc_path).expect("read synthetic boot context");
        let tv_type = crate::title::LINKED_TITLE_MANIFEST
            .as_ref()
            .map_or(fn64_boot_harness::TvType::Ntsc, |m| m.tv_standard);

        std::thread::Builder::new()
            .name("fn64-emu".into())
            .spawn(move || {
                for session in 0..2 {
                    let mut rdram = fn64_boot_harness::new_rdram(tv_type, &rom_bytes);
                    fn64_boot_harness::seed_ipl3_image(&mut rdram, &rom_bytes);
                    fn64_abi::load_rom(rom_bytes.clone());
                    let section_indices: Vec<_> = crate::recompiled::RECOMPILED_SECTION_GEOMETRY
                        .iter()
                        .map(|&(rom_addr, ram_addr, size)| {
                            fn64_abi::register_recompiled_section(rom_addr, ram_addr, size)
                        })
                        .collect();
                    for &section_key in &[0usize, 1, 2] {
                        fn64_abi::set_section_loaded(section_indices[section_key]);
                    }
                    fn64_boot_harness::seed_resident_sections(
                        &mut rdram,
                        &rom_bytes,
                        &crate::recompiled::RECOMPILED_SECTION_GEOMETRY[..3],
                    );
                    fn64_abi::configure_tv_type(tv_type);
                    let boot_context =
                        fn64_boot_harness::parse_boot_context(&bc_bytes, &rom_bytes, tv_type)
                            .expect("parse synthetic boot context");

                    {
                        let mut seeded = RdramViewMut::from_storage(&mut rdram);
                        seeded.write_u32(RdramAddr::from_offset(RUNNING_THREAD_OFFSET), SENTINEL);
                        seeded.write_u32(RdramAddr::from_offset(FIRST_READ_OFFSET), 0);
                        seeded.write_u32(RdramAddr::from_offset(CHILD_PRI_OFFSET), 0);
                        seeded.write_u32(RdramAddr::from_offset(KSEG1_READ_OFFSET), 0);
                    }

                    let rdram_ptr = rdram.as_mut_ptr();
                    let rdram_len = rdram.len();
                    let view = unsafe { RdramPtr::from_storage_ptr(rdram_ptr) };

                    unsafe {
                        crate::game::boot_rs_session(rdram_ptr, rdram_len, boot_context);
                    }
                    assert_eq!(
                        fn64_abi::host_evidence_snapshot().guest_running_thread_global,
                        expected_global_offset,
                        "session {session}: unexpected guest_running_thread_global after boot"
                    );

                    // Step 1: bootstrap thread 0 creates and starts child 7 (priority 20 > 10),
                    // suspending at osStartThread before child 7 executes its first instruction.
                    assert!(
                        fn64_abi::run_one_step(),
                        "session {session}: step 1 must run bootstrap thread 0"
                    );
                    assert_eq!(
                        unsafe { view.read_u32(RdramAddr::from_offset(RUNNING_THREAD_OFFSET)) },
                        SENTINEL,
                        "session {session}: bootstrap thread 0 must leave sentinel intact"
                    );
                    assert_eq!(
                        unsafe { view.read_u32(RdramAddr::from_offset(FIRST_READ_OFFSET)) },
                        0,
                        "session {session}: child 7 must not have executed during step 1"
                    );
                    assert_eq!(
                        fn64_abi::host_evidence_snapshot().thread_handles.len(),
                        1,
                        "session {session}: expected one registered OSThread handle after step 1"
                    );
                    assert!(!fn64_abi::is_thread_dead(CHILD_THREAD_ID));

                    // Step 2: child 7 resumes for the first time, reads the running-thread
                    // global via KSEG0 and KSEG1, queries osGetThreadPri(NULL), and returns.
                    assert!(
                        fn64_abi::run_one_step(),
                        "session {session}: step 2 must resume child 7"
                    );
                    assert!(
                        fn64_abi::is_thread_dead(CHILD_THREAD_ID),
                        "session {session}: child 7 must exit on its first resume"
                    );
                    assert_eq!(
                        unsafe { view.read_u32(RdramAddr::from_offset(FIRST_READ_OFFSET)) },
                        expected_child_read,
                        "session {session}: unexpected child 7 first KSEG0 read"
                    );
                    assert_eq!(
                        unsafe { view.read_u32(RdramAddr::from_offset(KSEG1_READ_OFFSET)) },
                        expected_child_read,
                        "session {session}: unexpected child 7 KSEG1 alias read"
                    );
                    assert_eq!(
                        unsafe { view.read_u32(RdramAddr::from_offset(CHILD_PRI_OFFSET)) },
                        CHILD_PRIORITY,
                        "session {session}: unexpected osGetThreadPri(NULL) in child 7"
                    );

                    fn64_abi::run_to_idle();
                    assert!(
                        fn64_abi::is_thread_dead(0),
                        "session {session}: thread 0 must finish during run_to_idle"
                    );

                    let _ = fn64_abi::teardown_and_reset_session();
                    let reset = fn64_abi::host_evidence_snapshot();
                    assert_eq!(
                        reset.guest_running_thread_global, None,
                        "session {session}: teardown must reset guest_running_thread_global"
                    );
                    assert!(
                        reset.thread_handles.is_empty(),
                        "session {session}: teardown must clear thread_handles"
                    );
                }

                // Runtime alias and conflict semantics after clean teardown.
                for (first, alias, conflict_vram) in [
                    (
                        0x8000_0000 | RUNNING_THREAD_OFFSET,
                        0xa000_0000 | RUNNING_THREAD_OFFSET,
                        0x8000_0000 | (RUNNING_THREAD_OFFSET + 4),
                    ),
                    (
                        0xa000_0000 | RUNNING_THREAD_OFFSET,
                        0x8000_0000 | RUNNING_THREAD_OFFSET,
                        0xa000_0000 | (RUNNING_THREAD_OFFSET + 4),
                    ),
                ] {
                    fn64_abi::set_guest_running_thread_global(first);
                    assert_eq!(
                        fn64_abi::host_evidence_snapshot().guest_running_thread_global,
                        Some(RUNNING_THREAD_OFFSET)
                    );
                    fn64_abi::set_guest_running_thread_global(alias);
                    assert_eq!(
                        fn64_abi::host_evidence_snapshot().guest_running_thread_global,
                        Some(RUNNING_THREAD_OFFSET)
                    );
                    let trapped = std::panic::catch_unwind(|| {
                        fn64_abi::set_guest_running_thread_global(conflict_vram);
                    });
                    assert!(
                        trapped.is_err(),
                        "conflicting running-thread global {conflict_vram:#010x} must trap"
                    );
                    assert_eq!(
                        fn64_abi::host_evidence_snapshot().guest_running_thread_global,
                        Some(RUNNING_THREAD_OFFSET),
                        "trapped conflict must not replace installed offset"
                    );
                    let _ = fn64_abi::teardown_and_reset_session();
                    assert_eq!(
                        fn64_abi::host_evidence_snapshot().guest_running_thread_global,
                        None
                    );
                }
            })
            .expect("spawn fn64-emu test thread")
            .join()
            .expect("fn64-emu test thread panicked");
    }

    #[cfg(fn64_cold_host_lookup)]
    #[test]
    #[ignore = "driven by scripts/test-cold-shell-link.py with synthetic fixture"]
    fn cold_boot_rs_session_publishes_running_thread_before_first_child_resume() {
        let global = crate::host_lookup::GUEST_RUNNING_THREAD_GLOBAL
            .expect("cold build expected verified running-thread global");
        assert_eq!(global.vram() & 0x1fff_ffff, RUNNING_THREAD_OFFSET);
        exercise_synthetic_boot_rs_session(Some(RUNNING_THREAD_OFFSET), CHILD_HANDLE_VRAM);
    }

    #[test]
    #[ignore = "driven by scripts/test-cold-shell-link.py with synthetic fixture"]
    fn boot_rs_session_without_verified_running_thread_global_preserves_sentinel() {
        #[cfg(fn64_cold_host_lookup)]
        assert_eq!(crate::host_lookup::GUEST_RUNNING_THREAD_GLOBAL, None);
        exercise_synthetic_boot_rs_session(None, SENTINEL);
    }

    #[test]
    fn guest_crash_home_notice_is_calm_ascii_and_reassures_player() {
        let report = fn64_abi::GuestCrashReport {
            export: "raw_mmio_read",
            message: "unmodeled register".to_owned(),
            location: None,
            backtrace: None,
            guest_thread: Some(1),
            device_time: None,
            vi_field: None,
        };
        let notice = crate::game::format_guest_crash_home_notice("Homebrew Sample", &report);
        assert!(notice.is_ascii(), "notice must be pure ASCII: {notice}");
        assert!(notice.contains("Homebrew Sample"), "{notice}");
        assert!(notice.contains("returned to Home"), "{notice}");
        assert!(notice.contains("library and saves are intact"), "{notice}");
        assert!(notice.contains("raw_mmio_read"), "{notice}");

        let fallback = crate::game::format_guest_crash_home_notice("   ", &report);
        assert!(fallback.starts_with("This game stopped unexpectedly"), "{fallback}");
    }
}

/// Apply per-session CLI/external-config video overrides and, when launching an
/// interactive non-capture desktop session, promote unconfigured player defaults
/// (Auto HD internal resolution, and Solo Screen Auto inside online rooms).
///
/// Explicit overrides (`session_video.*`) are applied BEFORE interactive player
/// defaults so `session_video.solo_screen_crop = None` never clobbers the
/// online-room Auto default while `Some(...)` overrides are strictly honored.
#[cfg(any(fn64_game_linked, fn64_runtime_rom, test))]
pub(crate) fn apply_launch_video_overrides(
    video: &mut crate::video_config::VideoConfig,
    session_video: &crate::cli::VideoKnobs,
    capture: bool,
    interactive_desktop: bool,
    in_online_room: bool,
    dynamic_fallback: bool,
) {
    video.hud_override = session_video.hud;
    // With the Couch Drawer carrying telemetry, a saved HUD choice does not
    // cover the game at launch unless explicitly requested via `--hud`.
    #[cfg(not(fn64_game_linked))]
    video.start_with_hud_hidden();
    video.instant_replay_override = session_video.instant_replay;
    video.input_overlay_override = session_video.input_overlay;
    video.resolution_override = session_video
        .render_scale
        .or_else(|| capture.then_some(crate::video_config::RenderResolution::Native));
    video.upscale_style_override = session_video.upscale_style;
    video.sprite_filter_override = session_video.sprite_filter;
    video.anisotropic_filtering_override = session_video.anisotropic_filtering;
    video.texture_filter_override = session_video.texture_filter;
    video.color_32bit_override = session_video.color_32bit;
    video.geometry_precision_override = session_video.geometry_precision;
    video.msaa_override = session_video.msaa;
    video.anti_aliasing_override = session_video.anti_aliasing;
    video.vi_deblur_override = session_video.vi_deblur;
    video.crt_override = session_video.crt;
    video.solo_screen_crop_override = session_video.solo_screen_crop;
    video.crop_inset_px_override = session_video.crop_inset_px;
    video.integer_scale_override = session_video.integer_scale;
    video.hdr_override = session_video.hdr;
    video.remaster_lighting_override = session_video.remaster_lighting;
    video.frame_rate_override = session_video.frame_rate;
    video.motion_interpolation_override = session_video.motion_interpolation;
    video.widescreen_mode_override = session_video.widescreen_mode;
    video.present_mode_override = session_video.present_mode;
    if !capture && interactive_desktop {
        video.apply_interactive_player_defaults_for_engine(in_online_room, dynamic_fallback);
    }
}

/// Only auto-load per-ROM `<data_dir>/fn64/cheats/<sha256>.gs` for offline
/// interactive desktop play (never in netplay/rooms or scripted/replay/perf/
/// capture measurement runs).
#[cfg(any(fn64_game_linked, fn64_runtime_rom, test))]
#[cfg_attr(fn64_game_linked, allow(dead_code))]
pub(crate) fn should_autoload_offline_cheats(knobs: &crate::cli::Knobs) -> bool {
    knobs.netplay.is_none()
        && knobs.room_link.is_none()
        && !knobs.no_memory_rules
        && knobs.is_interactive_desktop_play()
}

#[cfg(test)]
mod launch_wiring_tests {
    use super::*;
    use crate::cli::{FieldReplayPaths, Knobs};
    use crate::video_config::{RenderResolution, VideoConfig};
    use fn64_ui::settings::SoloScreenCrop;
    use std::net::SocketAddr;
    use std::path::PathBuf;

    fn base_knobs() -> Knobs {
        let mut knobs = Knobs::default();
        knobs.rom = Some(PathBuf::from("sample.z64"));
        knobs
    }

    fn loopback_room() -> SocketAddr {
        "127.0.0.1:4567".parse().unwrap()
    }

    #[test]
    fn launch_video_overrides_preserve_online_solo_screen_auto_and_honor_explicit_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let sha = "a".repeat(64);

        // 1. Online room with unset solo-screen -> Auto HD + Solo Screen Auto.
        let mut online_knobs = base_knobs();
        online_knobs.room_link = Some(loopback_room());
        let session_video = online_knobs.session_video_overrides_for_game(&sha, Some(dir.path()));
        let mut video = VideoConfig::load_in(Some(dir.path()), session_video.overscan);
        video.rom_sha = Some(sha.clone());
        apply_launch_video_overrides(
            &mut video,
            &session_video,
            false,
            online_knobs.is_interactive_desktop_play(),
            online_knobs.room_link.is_some(),
            false,
        );
        assert_eq!(video.game_resolution(), RenderResolution::Auto);
        assert_eq!(video.effective_solo_screen_crop(), SoloScreenCrop::Auto);

        // 2. Online room with explicit CLI override (--solo-screen=off) -> Off honored.
        let mut explicit_cli = base_knobs();
        explicit_cli.room_link = Some(loopback_room());
        explicit_cli.video_cli_overrides.solo_screen_crop = Some(SoloScreenCrop::Off);
        let session_cli = explicit_cli.session_video_overrides_for_game(&sha, Some(dir.path()));
        let mut video_cli = VideoConfig::load_in(Some(dir.path()), session_cli.overscan);
        video_cli.rom_sha = Some(sha.clone());
        apply_launch_video_overrides(
            &mut video_cli,
            &session_cli,
            false,
            explicit_cli.is_interactive_desktop_play(),
            explicit_cli.room_link.is_some(),
            false,
        );
        assert_eq!(video_cli.effective_solo_screen_crop(), SoloScreenCrop::Off);

        // 3. Offline desktop play with unset solo-screen -> Auto HD, Solo Screen stays Off.
        let offline_knobs = base_knobs();
        let session_off = offline_knobs.session_video_overrides_for_game(&sha, Some(dir.path()));
        let mut video_off = VideoConfig::load_in(Some(dir.path()), session_off.overscan);
        video_off.rom_sha = Some(sha);
        apply_launch_video_overrides(
            &mut video_off,
            &session_off,
            false,
            offline_knobs.is_interactive_desktop_play(),
            offline_knobs.room_link.is_some(),
            false,
        );
        assert_eq!(video_off.game_resolution(), RenderResolution::Auto);
        assert_eq!(video_off.effective_solo_screen_crop(), SoloScreenCrop::Off);

        // 4. Dynamic fallback caps Auto scale to 2x and MSAA to Off unless overridden.
        let mut dyn_video = VideoConfig::load_in(Some(dir.path()), None);
        dyn_video.rom_sha = Some("d".repeat(64));
        apply_launch_video_overrides(&mut dyn_video, &session_off, false, true, false, true);
        dyn_video.set_auto_resolved_scale(crate::video_config::ResolvedScale::X4);
        assert_eq!(
            dyn_video.effective_scale(),
            crate::video_config::ResolvedScale::X2
        );
        assert_eq!(dyn_video.effective_msaa(), crate::video_config::MsaaMode::Off);

        // 5. Saved `hud = true` stays hidden at launch when `session_video.hud`
        //    is None, while explicit `--hud` (`Some(true)`) shows the HUD.
        #[cfg(not(fn64_game_linked))]
        {
            let mut saved_hud = VideoConfig {
                hud: true,
                persist: false,
                ..VideoConfig::default()
            };
            let no_hud_knobs = base_knobs();
            let session_no_hud =
                no_hud_knobs.session_video_overrides_for_game(&"b".repeat(64), Some(dir.path()));
            assert_eq!(session_no_hud.hud, None);
            apply_launch_video_overrides(
                &mut saved_hud,
                &session_no_hud,
                false,
                true,
                false,
                false,
            );
            assert!(
                !saved_hud.hud_visible(),
                "saved hud=true must start hidden when --hud was not explicitly passed"
            );

            let mut explicit_hud = VideoConfig {
                hud: true,
                persist: false,
                ..VideoConfig::default()
            };
            let mut with_hud_knobs = base_knobs();
            with_hud_knobs.video_cli_overrides.hud = Some(true);
            let session_with_hud =
                with_hud_knobs.session_video_overrides_for_game(&"b".repeat(64), Some(dir.path()));
            assert_eq!(session_with_hud.hud, Some(true));
            apply_launch_video_overrides(
                &mut explicit_hud,
                &session_with_hud,
                false,
                true,
                false,
                false,
            );
            assert!(
                explicit_hud.hud_visible(),
                "explicit --hud (Some(true)) must remain visible at launch"
            );
        }
    }

    #[test]
    fn offline_cheats_autoload_only_in_interactive_desktop_play() {
        let interactive = base_knobs();
        assert!(should_autoload_offline_cheats(&interactive));

        let mut field_replay = base_knobs();
        field_replay.field_replay = Some(FieldReplayPaths {
            input: PathBuf::from("in.fields"),
            output: PathBuf::from("out.fields"),
        });
        assert!(!should_autoload_offline_cheats(&field_replay));

        let mut controller_replay = base_knobs();
        controller_replay.controller_replay = Some(PathBuf::from("pad.rec"));
        assert!(!should_autoload_offline_cheats(&controller_replay));

        let mut replay_flight = base_knobs();
        replay_flight.debug.replay_flight = Some(PathBuf::from("flight.bin"));
        assert!(!should_autoload_offline_cheats(&replay_flight));

        let mut input_probe = base_knobs();
        input_probe.diagnostics.input_probe = Some("probe".to_owned());
        assert!(!should_autoload_offline_cheats(&input_probe));

        let mut perf = base_knobs();
        perf.diagnostics.perf_report = Some(PathBuf::from("perf.json"));
        assert!(!should_autoload_offline_cheats(&perf));

        let mut frame_dump = base_knobs();
        frame_dump.diagnostics.frame_dump = Some(PathBuf::from("frame.png"));
        assert!(!should_autoload_offline_cheats(&frame_dump));

        let mut room = base_knobs();
        room.room_link = Some(loopback_room());
        assert!(!should_autoload_offline_cheats(&room));

        let mut disabled = base_knobs();
        disabled.no_memory_rules = true;
        assert!(!should_autoload_offline_cheats(&disabled));
    }
}
