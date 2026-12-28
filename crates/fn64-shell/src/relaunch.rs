//! Clean process relaunch (`execv` on Unix, spawn + exit on Windows) for the
//! pre-boot ROM Linker and `requires_restart` settings.
//!
//! Because `fn64-abi` and guest RDRAM are process-lifetime invariants once
//! `boot_thread0` runs, switching to a newly linked ROM or applying a boot-time
//! setting always flushes durable state and replaces the process image cleanly
//! instead of tearing down and re-entering guest coroutines in place.

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::Path;

/// Construct the argv list for relaunching the current executable.
///
/// When `rom_override` is `Some(path)`, any existing `--rom <val>` or
/// `--rom=<val>` argument in `current_args` is stripped and replaced with
/// `--rom <path>`, while preserving all other flags (`--profile-dir`,
/// `--render`, `--boot-context`, `--settings`, etc.).
pub fn build_relaunch_argv(current_args: &[OsString], rom_override: Option<&Path>) -> Vec<OsString> {
    let mut out = Vec::with_capacity(current_args.len() + 2);
    if let Some(first) = current_args.first() {
        out.push(first.clone());
    }
    let mut i = 1;
    while i < current_args.len() {
        let arg = &current_args[i];
        // `--no-native` is for one launch; a restart may be to go native.
        if arg == "--no-native" {
            i += 1;
            continue;
        }
        if rom_override.is_some() {
            if arg == "--rom" {
                // Skip both `--rom` and its value if present.
                i += if i + 1 < current_args.len() { 2 } else { 1 };
                continue;
            }
            if let Some(s) = arg.to_str() {
                if s.starts_with("--rom=") {
                    i += 1;
                    continue;
                }
            }
        }
        out.push(arg.clone());
        i += 1;
    }
    if let Some(rom) = rom_override {
        out.push(OsString::from("--rom"));
        out.push(rom.as_os_str().to_os_string());
    }
    out
}

/// `args` without `option` and its value, in either spelling.
pub fn without_option(args: &[OsString], option: &str) -> Vec<OsString> {
    let joined = format!("{option}=");
    let mut kept = Vec::with_capacity(args.len());
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == option {
            args.next();
        } else if !arg.to_str().is_some_and(|arg| arg.starts_with(&joined)) {
            kept.push(arg.clone());
        }
    }
    kept
}

/// Marks a game the player started in the app, so it may start with that
/// player's defaults, and never makes a saves folder. Scripts start games
/// without it and keep the plain ones.
pub const PLAYERS_GAME_FLAG: &str = "--players-game";

/// The player does not wait for this game's native build. A restart of the
/// same game keeps it; another game is another question.
pub const NO_BUILD_FIRST_FLAG: &str = "--no-build-first";

/// Suppress any `patch` configured in `fn64.toml` when launching an unpatched
/// ROM (shelf pick, dropped ROM, or online room match).
pub const NO_PATCH_FLAG: &str = "--no-patch";

/// Strip any `--patch` and add `--no-patch` once so a non-patched relaunch
/// never inherits a `patch` configured in `fn64.toml`.
pub fn with_no_patch_flag(argv: Vec<OsString>) -> Vec<OsString> {
    let mut argv = without_option(&argv, "--patch");
    if !argv.iter().any(|arg| arg == NO_PATCH_FLAG) {
        argv.push(NO_PATCH_FLAG.into());
    }
    argv
}

/// Relaunch into a ROM the player picked on the shelf or dropped on a window.
pub fn start_players_game(rom: &Path) -> io::Error {
    start_from_home(rom, StartedBy::Player, true)
}

/// Who started a game, and so what its relaunch looks like.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartedBy {
    /// Picked in the window.
    Player,
    /// Named by `--rom`, whose other options stay as they are.
    CommandLine,
}

/// Build the argv for relaunching into an unpatched ROM from the home window
/// or a dropped ROM: replaces `--rom`, strips `--patch`, and adds `--no-patch`
/// so a `patch` configured in `fn64.toml` never leaks onto the new game.
pub fn build_unpatched_home_argv(
    current_args: &[OsString],
    rom: &Path,
    started_by: StartedBy,
    build_first: bool,
) -> Vec<OsString> {
    let args = build_relaunch_argv(current_args, Some(rom));
    let args = with_no_patch_flag(args);
    home_argv(args, started_by, build_first)
}

/// Relaunch into a ROM from the home window (stripping any stale `--patch`
/// and passing `--no-patch` so `fn64.toml` `patch` cannot leak onto it).
pub fn start_from_home(rom: &Path, started_by: StartedBy, build_first: bool) -> io::Error {
    match std::env::current_exe() {
        Ok(exe) => {
            let current_args: Vec<OsString> = std::env::args_os().collect();
            let mut argv = build_unpatched_home_argv(&current_args, rom, started_by, build_first);
            if argv.is_empty() {
                argv.push(exe.as_os_str().to_os_string());
            } else {
                argv[0] = exe.as_os_str().to_os_string();
            }
            exec_args(&exe, argv)
        }
        Err(error) => error,
    }
}

/// Construct the argv list for launching a soft-patched ROM on the isolated
/// offline dynamic runtime: replaces `--rom` and `--patch`, strips any prior
/// `--no-patch`, forces `--no-native`, and strips any stale `--netplay-*`
/// options.
pub fn build_patched_relaunch_argv(
    current_args: &[OsString],
    rom: &Path,
    patch: &Path,
) -> Vec<OsString> {
    let mut argv = build_relaunch_argv(current_args, Some(rom));
    argv = without_option(&argv, "--patch");
    argv.retain(|arg| arg != NO_PATCH_FLAG);
    for opt in [
        "--netplay-role",
        "--netplay-bind",
        "--netplay-peer",
        "--netplay-session",
        "--netplay-delay",
        "--netplay-ports",
        "--netplay-soak-fields",
    ] {
        argv = without_option(&argv, opt);
    }
    argv.push(OsString::from("--patch"));
    argv.push(patch.as_os_str().to_os_string());
    argv.push(OsString::from("--no-native"));
    argv
}

/// Relaunch into a soft-patched ROM from the home window on the isolated
/// offline dynamic engine.
pub fn start_patched_from_home(rom: &Path, patch: &Path, started_by: StartedBy) -> io::Error {
    match std::env::current_exe() {
        Ok(exe) => {
            let current_args: Vec<OsString> = std::env::args_os().collect();
            let mut argv = build_patched_relaunch_argv(&current_args, rom, patch);
            if argv.is_empty() {
                argv.push(exe.as_os_str().to_os_string());
            } else {
                argv[0] = exe.as_os_str().to_os_string();
            }
            let argv = match started_by {
                StartedBy::Player => with_players_game_flag(argv),
                StartedBy::CommandLine => argv,
            };
            exec_args(&exe, argv)
        }
        Err(error) => error,
    }
}

fn home_argv(mut argv: Vec<OsString>, started_by: StartedBy, build_first: bool) -> Vec<OsString> {
    argv.retain(|arg| arg != NO_BUILD_FIRST_FLAG);
    if !build_first {
        argv.push(NO_BUILD_FIRST_FLAG.into());
    }
    match started_by {
        StartedBy::Player => with_players_game_flag(argv),
        StartedBy::CommandLine => argv,
    }
}

pub fn with_players_game_flag(mut argv: Vec<OsString>) -> Vec<OsString> {
    if !argv.iter().any(|arg| arg == PLAYERS_GAME_FLAG) {
        argv.push(PLAYERS_GAME_FLAG.into());
    }
    argv
}

/// Relaunch and room runners must not inherit a file dialog's temporary cwd.
pub fn child_command(exe: &Path, args: &[OsString]) -> std::process::Command {
    let mut child = std::process::Command::new(exe);
    child.args(args);
    #[cfg(windows)]
    child.current_dir(crate::windows_startup::launch_dir());
    child
}

/// Replace the current process image with a fresh invocation of the current
/// executable (optionally supplying `--rom <path>`). See [`exec`].
pub fn relaunch_process(rom_override: Option<&Path>) -> io::Error {
    match std::env::current_exe() {
        Ok(exe) => exec(&exe, rom_override),
        Err(error) => error,
    }
}

/// Replace the current process image with `exe`, keeping this process's
/// arguments apart from `--rom`.
///
/// Only returns on failure (on Unix `execv` replaces the process image in
/// place; on Windows the spawned child takes over and this process exits 0).
pub fn exec(exe: &Path, rom_override: Option<&Path>) -> io::Error {
    exec_args(exe, relaunch_args(exe, rom_override))
}

fn relaunch_args(exe: &Path, rom_override: Option<&Path>) -> Vec<OsString> {
    let current_args: Vec<OsString> = std::env::args_os().collect();
    let mut argv = build_relaunch_argv(&current_args, rom_override);
    if argv.is_empty() {
        argv.push(exe.as_os_str().to_os_string());
    } else {
        argv[0] = exe.as_os_str().to_os_string();
    }
    argv
}

fn exec_args(exe: &Path, argv: Vec<OsString>) -> io::Error {
    let _ = io::stdout().flush();
    let _ = io::stderr().flush();

    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let exe_c = match CString::new(exe.as_os_str().as_bytes()) {
            Ok(c) => c,
            Err(_) => {
                return io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "executable path contains interior NUL byte",
                );
            }
        };
        let mut c_args = Vec::with_capacity(argv.len());
        for arg in &argv {
            match CString::new(arg.as_os_str().as_bytes()) {
                Ok(c) => c_args.push(c),
                Err(_) => {
                    return io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "relaunch argument contains interior NUL byte",
                    );
                }
            }
        }
        let mut ptrs: Vec<*const libc::c_char> = c_args.iter().map(|s| s.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        unsafe {
            libc::execv(exe_c.as_ptr(), ptrs.as_ptr());
        }
        io::Error::last_os_error()
    }

    #[cfg(not(unix))]
    {
        match child_command(exe, &argv[1..]).spawn() {
            Ok(_) => std::process::exit(0),
            Err(err) => err,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn an_option_is_removed_in_both_spellings() {
        let args = os(&["--a", "1", "--b=2", "--bc", "--b", "3", "c"]);
        assert_eq!(
            without_option(&args, "--b"),
            os(&["--a", "1", "--bc", "c"])
        );
    }

    #[test]
    fn a_picked_game_is_marked_once_and_a_restart_keeps_the_mark() {
        let shelf = os(&["/app/fn64", "--profile-dir", "/tmp/p1"]);
        let picked = with_players_game_flag(build_relaunch_argv(&shelf, Some(Path::new("/a.z64"))));
        assert_eq!(
            picked,
            os(&[
                "/app/fn64",
                "--profile-dir",
                "/tmp/p1",
                "--rom",
                "/a.z64",
                "--players-game",
            ])
        );
        let next = with_players_game_flag(build_relaunch_argv(&picked, Some(Path::new("/b.z64"))));
        let marks = next.iter().filter(|arg| *arg == PLAYERS_GAME_FLAG).count();
        assert_eq!(marks, 1);

        assert_eq!(build_relaunch_argv(&picked, None), picked);
        let scripted = os(&["/app/fn64", "--rom", "/a.z64"]);
        assert_eq!(build_relaunch_argv(&scripted, None), scripted);
    }

    #[test]
    fn playing_without_waiting_is_for_one_game_and_its_restarts() {
        let shelf = os(&["/app/fn64", "--rom", "/a.z64"]);
        let now = home_argv(shelf.clone(), StartedBy::Player, false);
        assert_eq!(
            now,
            os(&[
                "/app/fn64",
                "--rom",
                "/a.z64",
                "--no-build-first",
                "--players-game"
            ])
        );
        assert_eq!(
            home_argv(now.clone(), StartedBy::Player, false).len(),
            now.len()
        );
        let restart = build_relaunch_argv(&now, Some(Path::new("/a.z64")));
        assert!(restart.iter().any(|arg| arg == NO_BUILD_FIRST_FLAG));
        let next = home_argv(now, StartedBy::Player, true);
        assert!(!next.iter().any(|arg| arg == NO_BUILD_FIRST_FLAG));

        // A script's launch stays one.
        assert_eq!(
            home_argv(shelf.clone(), StartedBy::CommandLine, true),
            shelf
        );
    }

    #[test]
    fn build_relaunch_argv_replaces_existing_rom_and_preserves_other_flags() {
        let base = os(&[
            "/app/fn64",
            "--profile-dir",
            "/tmp/p1",
            "--rom",
            "/old/cart.v64",
            "--render=wgpu",
        ]);
        let next = build_relaunch_argv(&base, Some(Path::new("/tmp/p1/roms/abc.z64")));
        assert_eq!(
            next,
            os(&[
                "/app/fn64",
                "--profile-dir",
                "/tmp/p1",
                "--render=wgpu",
                "--rom",
                "/tmp/p1/roms/abc.z64",
            ])
        );

        let eq_form = os(&["/app/fn64", "--rom=/old/cart.z64", "--settings"]);
        assert_eq!(
            build_relaunch_argv(&eq_form, Some(Path::new("/cache/abc.z64"))),
            os(&["/app/fn64", "--settings", "--rom", "/cache/abc.z64"])
        );

        // `None` preserves the ROM and settings (used for RestartNow).
        assert_eq!(build_relaunch_argv(&base, None), base);
        let once = os(&["/app/fn64", "--no-native", "--rom", "/a.z64"]);
        assert_eq!(
            build_relaunch_argv(&once, None),
            os(&["/app/fn64", "--rom", "/a.z64"])
        );
    }

    #[test]
    fn patched_relaunch_sets_rom_patch_and_no_native_and_strips_stale_flags() {
        let base = os(&[
            "/app/fn64",
            "--profile-dir",
            "/tmp/p1",
            "--rom",
            "/old.z64",
            "--no-patch",
            "--patch=/old.bps",
            "--netplay-role",
            "host",
        ]);
        let next = build_patched_relaunch_argv(&base, Path::new("/base.v64"), Path::new("/mod.bps"));
        assert_eq!(
            next,
            os(&[
                "/app/fn64",
                "--profile-dir",
                "/tmp/p1",
                "--rom",
                "/base.v64",
                "--patch",
                "/mod.bps",
                "--no-native",
            ])
        );
        // Switching back to an unpatched ROM drops `--patch` and adds `--no-patch`
        // once so a configured TOML `patch` cannot leak onto the new ROM.
        let unpatched =
            build_unpatched_home_argv(&next, Path::new("/clean.z64"), StartedBy::Player, true);
        assert!(!unpatched.iter().any(|arg| arg == "--patch" || arg == "/mod.bps"));
        assert_eq!(
            unpatched.iter().filter(|arg| *arg == NO_PATCH_FLAG).count(),
            1
        );
        // Switching again does not duplicate `--no-patch`.
        let unpatched2 =
            build_unpatched_home_argv(&unpatched, Path::new("/other.z64"), StartedBy::Player, true);
        assert_eq!(
            unpatched2.iter().filter(|arg| *arg == NO_PATCH_FLAG).count(),
            1
        );
    }
}
