//! One writer of save states and Load history per profile.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::files::PinnedStateDir;
use super::StateSlots;

const LOCK_FILE: &str = "profile.lock";

/// How long to wait for another holder. A relaunch on Windows starts the new
/// process before the old one has exited; on Unix it replaces the process.
const PATIENCE: Duration = Duration::from_secs(if cfg!(windows) { 3 } else { 0 });

#[derive(Debug, thiserror::Error)]
pub enum StatesLockError {
    #[error("another copy of fn64 has this profile open")]
    InUse,
    #[error("cannot lock the save-state folder: {0}")]
    Io(#[from] io::Error),
}

/// The right to write under one profile's save-state folder, held until drop.
///
/// The operating system owns the lock (`flock` on Unix, `LockFileEx` on
/// Windows) and releases it when the process ends in any way. The file itself
/// means nothing and is never deleted: a process could be about to lock it.
#[derive(Debug)]
pub struct StatesLock {
    states_dir: PathBuf,
    confined_states_dir: Option<Arc<PinnedStateDir>>,
    _file: File,
}

impl StatesLock {
    pub fn acquire(states_dir: &Path) -> Result<Self, StatesLockError> {
        Self::acquire_within(states_dir, PATIENCE)
    }

    /// Acquire the save-state lock strictly inside `confined_root` (an isolated
    /// M2 mod-profile child root `mods/v1/<B>/<R>`), walking `states_dir`
    /// through pinned directory handles (`O_DIRECTORY | O_NOFOLLOW`) without
    /// creating missing directories or following symlinks, and opening
    /// `profile.lock` directly through `openat(..., O_CREAT | O_NOFOLLOW)`.
    pub fn acquire_confined(
        confined_root: &Path,
        states_dir: &Path,
    ) -> Result<Self, StatesLockError> {
        let mut dir = PinnedStateDir::open_root(confined_root)?;
        let canonical_root = std::fs::canonicalize(confined_root)?;
        let rel = states_dir
            .strip_prefix(confined_root)
            .or_else(|_| states_dir.strip_prefix(&canonical_root))
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "states directory is outside confined child profile root",
                )
            })?;
        let mut canonical_states = canonical_root;
        for comp in rel.components() {
            let std::path::Component::Normal(seg) = comp else {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "confined states path contains non-normal component",
                )
                .into());
            };
            let seg_str = seg.to_str().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "non-UTF-8 states component")
            })?;
            dir = dir.open_subdir(seg_str)?;
            canonical_states.push(seg);
        }
        let file = dir.open_lock(LOCK_FILE)?;
        let deadline = Instant::now() + PATIENCE;
        loop {
            match file.try_lock() {
                Ok(()) => {
                    return Ok(Self {
                        states_dir: canonical_states,
                        confined_states_dir: Some(Arc::new(dir)),
                        _file: file,
                    });
                }
                Err(TryLockError::Error(error)) => return Err(error.into()),
                Err(TryLockError::WouldBlock) if Instant::now() >= deadline => {
                    return Err(StatesLockError::InUse);
                }
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    /// The slots and Load history of one ROM in the locked folder.
    pub fn slots(&self, rom_sha256: [u8; 32]) -> StateSlots {
        StateSlots::new(&self.states_dir, rom_sha256)
    }

    /// Open confined slots and Load history for `rom_sha256` strictly through
    /// pinned directory handles for `<states>/<D>` and `<states>/<D>/undo`.
    /// Fails closed if either directory is a symlink or non-directory.
    pub fn slots_confined(&self, rom_sha256: [u8; 32]) -> Result<StateSlots, StatesLockError> {
        let Some(states_dir) = &self.confined_states_dir else {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "StatesLock was not acquired in confined mode",
            )
            .into());
        };
        let digest: String = rom_sha256.iter().map(|byte| format!("{byte:02x}")).collect();
        let rom_dir = Arc::new(states_dir.open_or_create_subdir(&digest)?);
        let undo_dir = Arc::new(rom_dir.open_or_create_subdir("undo")?);
        Ok(StateSlots::new_confined(
            &self.states_dir,
            rom_sha256,
            rom_dir,
            undo_dir,
        ))
    }

    fn acquire_within(states_dir: &Path, patience: Duration) -> Result<Self, StatesLockError> {
        std::fs::create_dir_all(states_dir)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(states_dir.join(LOCK_FILE))?;
        let deadline = Instant::now() + patience;
        loop {
            match file.try_lock() {
                Ok(()) => {
                    return Ok(Self {
                        states_dir: states_dir.to_owned(),
                        confined_states_dir: None,
                        _file: file,
                    })
                }
                Err(TryLockError::Error(error)) => return Err(error.into()),
                Err(TryLockError::WouldBlock) if Instant::now() >= deadline => {
                    return Err(StatesLockError::InUse)
                }
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead as _, BufReader, Read as _};
    use std::process::{Command, Stdio};

    #[test]
    fn one_holder_per_profile() {
        let root = tempfile::tempdir().expect("temp dir");
        let (one, two) = (root.path().join("one"), root.path().join("two"));
        let held = StatesLock::acquire(&one).expect("first");
        let refused = StatesLock::acquire_within(&one, Duration::ZERO);
        assert!(matches!(refused, Err(StatesLockError::InUse)));
        StatesLock::acquire(&two).expect("another profile");
        drop(held);
        StatesLock::acquire(&one).expect("after release");
    }

    #[test]
    fn a_wait_covers_a_holder_that_is_about_to_exit() {
        let root = tempfile::tempdir().expect("temp dir");
        let held = StatesLock::acquire(root.path()).expect("first");
        let exiting = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(held);
        });
        StatesLock::acquire_within(root.path(), Duration::from_secs(30)).expect("second");
        exiting.join().expect("holder");
    }

    const HOLD: &str = "STATES_LOCK_TEST_HOLD";

    /// Runs itself in a second process, which locks the folder and is killed.
    #[test]
    fn a_killed_process_leaves_no_lock_behind() {
        if let Some(directory) = std::env::var_os(HOLD) {
            let _held = StatesLock::acquire(Path::new(&directory)).expect("child lock");
            println!("\nheld");
            let _ = std::io::stdin().read(&mut [0]);
            unreachable!("the parent kills this process");
        }
        let root = tempfile::tempdir().expect("temp dir");
        let mut child = Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", "--nocapture"])
            .arg("save_states::lock::tests::a_killed_process_leaves_no_lock_behind")
            .env(HOLD, root.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("second process");
        let output = BufReader::new(child.stdout.take().expect("stdout"));
        let held = output.lines().any(|line| line.expect("line") == "held");
        assert!(held, "the second process never locked the folder");
        let refused = StatesLock::acquire_within(root.path(), Duration::ZERO);
        assert!(matches!(refused, Err(StatesLockError::InUse)));
        child.kill().expect("kill");
        child.wait().expect("wait");
        StatesLock::acquire(root.path()).expect("the dead process holds nothing");
    }
}
