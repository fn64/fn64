//! Notices a native game that crashed before it started.
//!
//! A marker beside the build names the process that is starting it. The first
//! frame removes it, and so does every way a player ends a game: a clean exit,
//! or SIGINT, SIGTERM and SIGHUP from the terminal it was started in. One left
//! behind by a dead process therefore means a crash, or a start that hung
//! until it was killed. Native builds need Unix, and so does this.

use std::path::Path;

/// Whether the process that left `marker` died before its game started.
#[cfg(unix)]
pub fn crashed(marker: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(marker) else {
        return false;
    };
    let Ok(pid) = text.trim().parse::<libc::pid_t>() else {
        return true;
    };
    // SAFETY: signal 0 only asks whether the process exists.
    let alive = unsafe { libc::kill(pid, 0) } == 0
        || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    !alive
}

#[cfg(not(unix))]
pub fn crashed(_marker: &Path) -> bool {
    false
}

/// This process is the native game `marker` was left for.
#[cfg(unix)]
pub fn begin(marker: &Path) {
    use std::os::unix::ffi::OsStrExt as _;
    let marker = std::ffi::CString::new(marker.as_os_str().as_bytes());
    unix::begin(marker.expect("this process was started from the same folder"));
}

#[cfg(not(unix))]
pub fn begin(_marker: &Path) {}

/// The game started, or the player ended it. Costs nothing once called.
pub fn over() {
    #[cfg(unix)]
    unix::over();
}

#[cfg(unix)]
mod unix {
    use std::ffi::{c_char, c_int, CString};
    use std::sync::atomic::{AtomicPtr, Ordering};

    /// The marker, until the game starts. Leaked, so a signal handler can
    /// never see it freed.
    static MARKER: AtomicPtr<c_char> = AtomicPtr::new(std::ptr::null_mut());

    pub fn begin(marker: CString) {
        MARKER.store(marker.into_raw(), Ordering::SeqCst);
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
    }

    pub fn over() {
        let marker = MARKER.swap(std::ptr::null_mut(), Ordering::SeqCst);
        if !marker.is_null() {
            // SAFETY: a leaked C string. unlink(2) is async-signal-safe.
            unsafe { libc::unlink(marker) };
        }
    }

    /// End as the signal would have, but not as a crash.
    extern "C" fn quit(signal: c_int) {
        over();
        // SAFETY: both are async-signal-safe.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
    }
}
