//! A build's process group, which can be stopped and never outlives fn64.
//!
//! A small shell process, the guard, waits on a pipe only fn64 writes to. If
//! fn64 quits, crashes, is killed or replaces its image, the pipe closes and
//! the guard kills the group. SIGKILL also ends stopped processes. The builder
//! waits for a go signal that is sent once its guard exists, so no build is
//! ever unguarded.
//!
//! Spawn under one lock: a child forked while another build's pipes are being
//! made could inherit them and hide fn64's death from that build's guard.

use std::io;
use std::process::{Child, Command, Stdio};

pub struct Guarded {
    pub builder: Child,
    pub leash: Leash,
}

/// Start `command` in a process group of its own, with its stdout piped.
#[cfg(unix)]
pub fn spawn(command: &Command, stderr: Stdio) -> io::Result<Guarded> {
    unix::spawn(command, stderr)
}

#[cfg(not(unix))]
pub fn spawn(_command: &Command, _stderr: Stdio) -> io::Result<Guarded> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "native builds need macOS or Linux",
    ))
}

/// Give this thread only what a running game leaves over.
pub fn run_thread_in_background() {
    #[cfg(target_os = "macos")]
    // SAFETY: setpriority(2) takes no pointers; 0 names the calling thread.
    let result = unsafe { libc::setpriority(libc::PRIO_DARWIN_THREAD, 0, libc::PRIO_DARWIN_BG) };
    #[cfg(all(unix, not(target_os = "macos")))]
    // SAFETY: setpriority(2) takes no pointers; on Linux 0 names the calling
    // thread.
    let result = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 19) };
    #[cfg(unix)]
    if result != 0 {
        eprintln!(
            "[fn64-shell] cannot lower a native build thread's priority: {}",
            io::Error::last_os_error()
        );
    }
}

/// Never exists: [`spawn`] fails here.
#[cfg(not(unix))]
pub struct Leash(std::convert::Infallible);

#[cfg(not(unix))]
impl Leash {
    pub fn stop(&self) {
        match self.0 {}
    }

    pub fn resume(&self) {
        match self.0 {}
    }

    pub fn kill(&mut self) {
        match self.0 {}
    }

    pub fn release(self) {
        match self.0 {}
    }
}

#[cfg(unix)]
pub use unix::Leash;

#[cfg(unix)]
mod unix {
    use super::Guarded;
    use std::io::{self, Write as _};
    use std::os::unix::process::CommandExt as _;
    use std::process::{Child, ChildStdin, Command, Stdio};

    const GATE: &str = r#"read -r go && exec "$@" </dev/null"#;
    /// Killing twice catches a process forked during the first pass.
    const GUARD: &str = r#"read -r finished || {
        kill -s KILL -- "-$0"; sleep 0.1; kill -s KILL -- "-$0"; } 2>/dev/null"#;

    /// Holds a running builder's group. Dropping it kills the group.
    pub struct Leash {
        group: libc::pid_t,
        /// `None` once the guard has been told to kill.
        pipe: Option<ChildStdin>,
        guard: Child,
    }

    pub fn spawn(command: &Command, stderr: Stdio) -> io::Result<Guarded> {
        let mut gated = Command::new("/bin/sh");
        gated
            .args(["-c", GATE, "fn64-build"])
            .arg(command.get_program())
            .args(command.get_args())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .process_group(0);
        for (key, value) in command.get_envs() {
            match value {
                Some(value) => gated.env(key, value),
                None => gated.env_remove(key),
            };
        }
        if let Some(dir) = command.get_current_dir() {
            gated.current_dir(dir);
        }
        let mut builder = gated.spawn()?;
        let mut go = builder.stdin.take().expect("the gate's stdin is piped");
        let started = Command::new("/bin/sh")
            .args(["-c", GUARD, &builder.id().to_string()])
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .and_then(|mut guard| {
                let leash = Leash {
                    group: builder.id() as libc::pid_t,
                    pipe: guard.stdin.take(),
                    guard,
                };
                go.write_all(b"go\n").map(|()| leash)
            });
        drop(go);
        match started {
            Ok(leash) => Ok(Guarded { builder, leash }),
            Err(error) => {
                // The gate saw its pipe close and exits by itself.
                let _ = builder.wait();
                Err(error)
            }
        }
    }

    impl Leash {
        /// Stop the group where it is. Repeat while it should stay stopped: a
        /// process forked during one pass is caught by the next.
        pub fn stop(&self) {
            self.signal(libc::SIGSTOP);
        }

        pub fn resume(&self) {
            self.signal(libc::SIGCONT);
        }

        fn signal(&self, signal: libc::c_int) {
            // SAFETY: kill(2) takes no pointers. The builder leads this group
            // and is not reaped before its leash is released, so the id cannot
            // name another group.
            unsafe {
                libc::kill(-self.group, signal);
            }
        }

        /// Have the guard kill the group, without waiting for it.
        pub fn kill(&mut self) {
            self.pipe = None;
        }

        /// The builder ended. Call before reaping it: a reaped id can be
        /// reused, and the guard must not kill its next owner.
        pub fn release(mut self) {
            if let Some(mut pipe) = self.pipe.take() {
                if let Err(error) = pipe.write_all(b"finished\n") {
                    eprintln!("[fn64-shell] a native build lost its guard: {error}");
                }
            }
        }
    }

    impl Drop for Leash {
        fn drop(&mut self) {
            self.pipe = None;
            let _ = self.guard.wait();
        }
    }
}
