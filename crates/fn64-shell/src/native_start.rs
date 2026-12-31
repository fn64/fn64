//! Notices a native game that crashes at the start or soon after it.
//!
//! Each launch of a native game leaves a marker beside the build. It is named
//! after that build and held by a file lock, which passes from the launcher to
//! the game it becomes. [`EARLY_PLAY`] survived removes it, and so does every
//! end that fn64 or the player chose: an exit, or SIGINT, SIGTERM and SIGHUP
//! from the terminal. A marker nobody holds is a start that crashed, or hung
//! until it was killed.
//!
//! One of those can be a forced quit or a power cut. So the next launch uses
//! the dynamic engine, the one after that tries the native game once more, and
//! only a second crash without a good start in between condemns the build.
//! Native builds need Unix, and so does this.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use crate::aot_manager::{exists, new_file, remove_children, remove_if_there};

/// The fields a game plays before its start was a good one: a minute at 60 Hz.
/// The trial plays up to 600 fields without input, passing early once a build
/// stays up cleanly for 30 additional fields after producing its first non-flat
/// native picture. A minute also covers what a player does first: leave the
/// title screen, load a save, open the drawer. A build that breaks later leaves
/// time to choose Instant Play, and a longer count would take more of the
/// player's own forced quits for crashes.
pub const EARLY_PLAY: u32 = 3_600;

const STARTING: &str = "starting-";
/// A marker whose crash has been answered with the dynamic engine.
const CRASHED: &str = "crashed-";

/// What the starts so far say about the next one.
pub enum Next {
    /// Become the native game, whose marker this is.
    Native(Marker),
    /// It crashed last time: play this time without it.
    Dynamic,
    /// It crashed twice in a row.
    Never,
}

/// The marker of a start under way.
pub struct Marker {
    path: PathBuf,
    /// Outlives an exec, with the lock on it.
    held: File,
}

/// The markers of starts of `build` that crashed and were not answered yet.
fn dead_starts(game: &Path, build: &str) -> io::Result<Vec<PathBuf>> {
    let marker = format!("{STARTING}{build}-");
    let mut dead = Vec::new();
    for file in std::fs::read_dir(game)? {
        let file = file?;
        if file.file_name().to_string_lossy().starts_with(&marker) && is_dead(&file.path()) {
            dead.push(file.path());
        }
    }
    Ok(dead)
}

fn crashed_marker(game: &Path, build: &str) -> PathBuf {
    game.join(format!("{CRASHED}{build}"))
}

/// Why a start of `build` now would not be the native game. Changes nothing.
pub fn refusal(game: &Path, build: &str) -> io::Result<Option<&'static str>> {
    let dead = dead_starts(game, build)?.len();
    Ok(match (dead, exists(&crashed_marker(game, build))?) {
        (0, _) => None,
        (1, false) => Some(CRASHED_ONCE),
        _ => Some(CRASHED_TWICE),
    })
}

/// Why [`Next::Dynamic`]: one early crash falls back to Dynamic for the next launch.
pub const CRASHED_ONCE: &str = "it crashed early last time, so the next start uses Instant Play";

/// Why [`Next::Never`].
pub const CRASHED_TWICE: &str = "it crashed twice in the first minute of play";

/// Decide about starting `build`, a native game in the cache folder `game`.
/// One process at a time: the caller holds the game's launch lock.
pub fn next(game: &Path, build: &str) -> io::Result<Next> {
    let crashed = crashed_marker(game, build);
    let dead = dead_starts(game, build)?;
    match (dead.as_slice(), exists(&crashed)?) {
        ([], _) => {
            let path = game.join(format!("{STARTING}{build}-{}", std::process::id()));
            let held = new_file(&path)?;
            let marker = Marker { path, held };
            let ready = marker.held.lock();
            #[cfg(unix)]
            let ready = ready.and_then(|()| unix::pass_on(&marker.held));
            match ready {
                Ok(()) => Ok(Next::Native(marker)),
                // Left behind, it would read as a crash.
                Err(error) => marker.give_up().and(Err(error)),
            }
        }
        ([one], false) => std::fs::rename(one, crashed).map(|()| Next::Dynamic),
        _ => Ok(Next::Never),
    }
}

/// Whether the process that left `marker` ended without removing it.
fn is_dead(marker: &Path) -> bool {
    File::open(marker).is_ok_and(|file| file.try_lock().is_ok())
}

/// Forget the crashes of `build`, or of every build, in the cache folder `game`.
pub fn forget(game: &Path, build: Option<&str>) -> io::Result<()> {
    remove_children(game, |name, _| {
        let text = name.to_string_lossy();
        let of_it = |found: &str| build.is_none_or(|build| build == found);
        if let Some(crashed) = text.strip_prefix(CRASHED) {
            return of_it(crashed);
        }
        started_build(&text).is_some_and(of_it) && is_dead(&game.join(name))
    })
}

/// The build in the name of a marker of a start.
fn started_build(marker: &str) -> Option<&str> {
    let (build, _process) = marker.strip_prefix(STARTING)?.rsplit_once('-')?;
    Some(build)
}

impl Marker {
    /// The game was not started after all.
    pub fn give_up(&self) -> io::Result<()> {
        remove_if_there(&self.path)
    }
}

/// This process is the native game in the cache folder `game`. Returns whether
/// a launch chose it, which leaves a marker with this process's id.
pub fn begin(game: &Path) -> bool {
    #[cfg(unix)]
    return unix::begin(game);
    #[cfg(not(unix))]
    {
        let _ = game;
        false
    }
}

/// Counts a game's fields up to [`EARLY_PLAY`].
#[derive(Debug, PartialEq, Eq)]
pub struct EarlyPlay {
    left: u32,
}

impl Default for EarlyPlay {
    fn default() -> Self {
        Self::of(EARLY_PLAY)
    }
}

impl EarlyPlay {
    pub fn of(fields: u32) -> Self {
        Self { left: fields }
    }

    /// One more field was played whole.
    pub fn note_field(&mut self) {
        if self.left > 0 {
            self.left -= 1;
            if self.left == 0 {
                good_start();
            }
        }
    }
}

/// Forget this start and the crashes before it. Another window may have
/// replaced the build meanwhile: the new one's crashes are not this one's.
fn good_start() {
    #[cfg(unix)]
    if let Some(marker) = unix::remove_marker() {
        let game = marker.parent().expect("a marker is in a cache folder");
        let name = marker.file_name().unwrap_or_default().to_string_lossy();
        if let Err(error) = forget(game, started_build(&name)) {
            eprintln!("[fn64-shell] cannot forget an earlier native crash: {error}");
        }
    }
}

/// This process is about to end or become another, on purpose.
pub fn ended() {
    #[cfg(unix)]
    unix::ended();
}

#[cfg(unix)]
mod unix {
    use std::ffi::{c_char, c_int, CStr, CString, OsStr};
    use std::fs::File;
    use std::io::{self, Write as _};
    use std::os::fd::{AsRawFd as _, RawFd};
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

    /// The marker, until the start is a good one. Leaked, so a signal handler can
    /// never see it freed.
    static MARKER: AtomicPtr<c_char> = AtomicPtr::new(std::ptr::null_mut());
    /// A panic may still end in an orderly exit.
    static PANICKED: AtomicBool = AtomicBool::new(false);

    fn set_descriptor_flags(fd: RawFd, flags: c_int) -> io::Result<()> {
        // SAFETY: F_SETFD takes no pointers, and any number may be passed.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, flags) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Keep `held` open in the program this process becomes, and tell it where.
    pub fn pass_on(mut held: &File) -> io::Result<()> {
        write!(held, "{}", held.as_raw_fd())?;
        set_descriptor_flags(held.as_raw_fd(), 0)
    }

    pub fn begin(game: &Path) -> bool {
        // Becoming the game kept the launcher's process id.
        let own = format!("-{}", std::process::id());
        let marker = std::fs::read_dir(game).into_iter().flatten().flatten();
        let marker = marker.map(|file| file.file_name()).find(|name| {
            let name = name.to_string_lossy();
            name.starts_with(super::STARTING) && name.ends_with(&own)
        });
        let Some(marker) = marker.map(|name| game.join(name)) else {
            return false;
        };
        // What the game starts must not go on holding the lock after it.
        let fd = std::fs::read_to_string(&marker).ok();
        if let Some(fd) = fd.and_then(|fd| fd.parse().ok()) {
            // Only fails if it is not open, and then nothing inherits it.
            if let Err(error) = set_descriptor_flags(fd, libc::FD_CLOEXEC) {
                eprintln!("[fn64-shell] cannot keep a native start to this process: {error}");
            }
        }
        let path = CString::new(marker.into_os_string().as_bytes());
        let path = path.expect("this process was started from the same folder");
        MARKER.store(path.into_raw(), Ordering::SeqCst);

        let report = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic| {
            PANICKED.store(true, Ordering::SeqCst);
            report(panic);
        }));
        // SAFETY: `ended` may run at exit, on any thread.
        unsafe { libc::atexit(ended) };
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            let handler = quit as extern "C" fn(c_int) as libc::sighandler_t;
            // SAFETY: `quit` only makes async-signal-safe calls.
            unsafe {
                // `nohup` and friends asked for it to be ignored.
                if libc::signal(signal, handler) == libc::SIG_IGN {
                    libc::signal(signal, libc::SIG_IGN);
                }
            }
        }
        true
    }

    /// Remove this start's marker and return where it was. Async-signal-safe.
    pub fn remove_marker() -> Option<&'static Path> {
        let marker = MARKER.swap(std::ptr::null_mut(), Ordering::SeqCst);
        if marker.is_null() {
            return None;
        }
        // SAFETY: a leaked C string. unlink(2) is async-signal-safe.
        let path = unsafe {
            libc::unlink(marker);
            CStr::from_ptr(marker)
        };
        Some(Path::new(OsStr::from_bytes(path.to_bytes())))
    }

    /// Async-signal-safe.
    pub extern "C" fn ended() {
        if !PANICKED.load(Ordering::SeqCst) {
            remove_marker();
        }
    }

    /// End as the signal would have, but not as a crash.
    extern "C" fn quit(signal: c_int) {
        ended();
        // SAFETY: both are async-signal-safe.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
    }
}
