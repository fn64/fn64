//! A build's process group, which never outlives its builder or fn64.
//!
//! A small shell process, the guard, waits on a pipe held by fn64. When the
//! build ends, or fn64 quits, crashes, is killed or replaces its image, the
//! pipe closes and the guard kills the group. The builder waits for a go
//! signal that is sent once its guard exists, so no build is ever unguarded.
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
    pub fn kill(&mut self) {
        match self.0 {}
    }
}

#[cfg(not(unix))]
pub fn wait_for_exit(_builder: &Child) {}

#[cfg(unix)]
pub use unix::{wait_for_exit, Leash};

#[cfg(unix)]
mod unix {
    use super::Guarded;
    use std::io::{self, Write as _};
    use std::os::unix::process::CommandExt as _;
    use std::process::{Child, ChildStdin, Command, Stdio};

    const GATE: &str = r#"read -r go && exec "$@" </dev/null"#;
    /// Killing twice catches a process forked during the first pass.
    const GUARD: &str = r#"read -r closed
        { kill -s KILL -- "-$0"; sleep 0.1; kill -s KILL -- "-$0"; } 2>/dev/null"#;

    /// Holds a builder's group. Dropping it kills what is left of the group:
    /// do so before reaping the builder, whose id could then name another.
    pub struct Leash {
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

    /// Wait until the builder itself ended, whatever became of its children
    /// and its output, without reaping it.
    pub fn wait_for_exit(builder: &Child) {
        loop {
            // SAFETY: an all-zero siginfo_t is valid, and waitid(2) only
            // writes to it.
            let result = unsafe {
                let mut info: libc::siginfo_t = std::mem::zeroed();
                let flags = libc::WEXITED | libc::WNOWAIT;
                libc::waitid(libc::P_PID, builder.id(), &mut info, flags)
            };
            if result == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return;
            }
        }
    }

    impl Leash {
        /// Have the guard kill the group, without waiting for it.
        pub fn kill(&mut self) {
            self.pipe = None;
        }
    }

    impl Drop for Leash {
        fn drop(&mut self) {
            self.pipe = None;
            let _ = self.guard.wait();
        }
    }
}
