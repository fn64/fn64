//! After the player closes a game, its native build goes on in a process of
//! its own, without a window, and only for as long as that build takes.
//!
//! Many games are started from scripts that never open the home window, so
//! this may be the only time a build can run without a game beside it.

use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::aot_manager::AotManager;
use crate::aot_policy::Play;
use crate::cli::Knobs;

const OPTION: &str = "--finish-native-build";

/// Leave the build of the game this process just closed to a new process with
/// the same arguments, so the same profile, settings and ROM.
pub fn start() -> io::Result<()> {
    let exe = crate::relaunch::preferred_shell_exe()?;
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    let mut args = crate::relaunch::without_option(&args, crate::relaunch::HOME_EXE_FLAG);
    args.push(OPTION.into());
    detached(&exe, &args).spawn().map(drop)
}

/// A process that outlives this one and the terminal it was started from.
pub fn detached(program: &Path, args: &[OsString]) -> Command {
    let mut process = crate::relaunch::child_command(program, args);
    process
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    // SAFETY: setsid(2) is async-signal-safe.
    unsafe {
        // Closing a terminal ends every process of its session.
        std::os::unix::process::CommandExt::pre_exec(&mut process, || match libc::setsid() {
            -1 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    process
}

/// Be that process. Returns when the game is built, or had to give way.
pub fn run(knobs: &Knobs) {
    let Some(target) = crate::aot_manager::EffectiveRomSource::from_knobs(knobs) else {
        return;
    };
    let (paths, config_file) = (knobs.profile_paths(), knobs.config_file());
    if matches!(
        target,
        crate::aot_manager::EffectiveRomSource::ModProfile { .. }
    ) && crate::aot_manager::effective_rom_identity(&paths, &target).is_err()
    {
        return;
    }
    let beside_game = knobs.native.beside_game;
    AotManager::new(&paths, config_file, beside_game, Play::Nothing, || {}).finish_target(target);
}
