//! One writer of save states and Load history per game within a profile.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::files::PinnedStateDir;
use super::StateSlots;

/// How long to wait for another holder. A relaunch on Windows starts the new
/// process before the old one has exited; on Unix it replaces the process.
const PATIENCE: Duration = Duration::from_secs(if cfg!(windows) { 3 } else { 0 });

#[derive(Debug, thiserror::Error)]
pub enum StatesLockError {
    #[error("another fn64 window is already running this game")]
    InUse,
    #[error("cannot lock this game's save-state folder: {0}")]
    Io(#[from] io::Error),
}

/// The right to write one game's save states and Load history under a profile,
/// held until drop.
///
/// The operating system owns the lock (`flock` on Unix, `LockFileEx` on
/// Windows) and releases it when the process ends in any way. The lock file
/// (`<states>/<rom-digest>.lock`) itself means nothing and is never deleted: a
/// process could be about to lock it.
#[derive(Debug)]
pub struct StatesLock {
    states_dir: PathBuf,
    rom_sha256: [u8; 32],
    confined_states_dir: Option<Arc<PinnedStateDir>>,
    _file: File,
}

fn rom_digest_hex(rom_sha256: [u8; 32]) -> String {
    rom_sha256.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn lock_file_name(rom_sha256: [u8; 32]) -> String {
    format!("{}.lock", rom_digest_hex(rom_sha256))
}

fn append_lock_suffix(path: &Path) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(".lock");
    name.into()
}

/// Follow any symlinks along `path` without creating directories.
fn follow_path(path: &Path) -> io::Result<PathBuf> {
    match fs::canonicalize(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        found => return found,
    }
    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let canonical_parent = fs::canonicalize(parent)?;
    let entry = canonical_parent.join(name);
    match fs::read_link(&entry) {
        Ok(target) => follow_path(&canonical_parent.join(target)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(entry),
        Err(error) => Err(error),
    }
}

/// Resolve `<states>/<rom-digest>.lock` after following any symlinks on
/// `states_dir` or `states_dir/<rom-digest>` so two profiles sharing one
/// game's save-state folder share its lock.
fn resolve_lock_path(states_dir: &Path, rom_sha256: [u8; 32]) -> io::Result<PathBuf> {
    let digest = rom_digest_hex(rom_sha256);
    let canonical_states = fs::canonicalize(states_dir)?;
    let rom_dir = canonical_states.join(&digest);
    let target = match fs::symlink_metadata(&rom_dir) {
        Ok(meta) if meta.file_type().is_symlink() => follow_path(&rom_dir)?,
        Ok(_) => rom_dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => rom_dir,
        Err(error) => return Err(error),
    };
    Ok(append_lock_suffix(&target))
}

impl StatesLock {
    /// Acquire the exclusive per-game save-state lock for `rom_sha256` under
    /// `states_dir`. Different games in the same profile acquire independent
    /// locks and never block each other.
    pub fn acquire(states_dir: &Path, rom_sha256: [u8; 32]) -> Result<Self, StatesLockError> {
        Self::acquire_within(states_dir, rom_sha256, PATIENCE)
    }

    /// Acquire the per-game save-state lock strictly inside `confined_root`
    /// (an isolated M2 mod-profile child root `mods/v1/<B>/<R>`), walking
    /// `states_dir` through pinned directory handles (`O_DIRECTORY | O_NOFOLLOW`)
    /// without creating missing directories or following symlinks, and opening
    /// `<rom-digest>.lock` directly through `openat(..., O_CREAT | O_NOFOLLOW)`.
    pub fn acquire_confined(
        confined_root: &Path,
        states_dir: &Path,
        rom_sha256: [u8; 32],
    ) -> Result<Self, StatesLockError> {
        let mut dir = PinnedStateDir::open_root(confined_root)?;
        let canonical_root = fs::canonicalize(confined_root)?;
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
        let file = dir.open_lock(&lock_file_name(rom_sha256))?;
        let deadline = Instant::now() + PATIENCE;
        loop {
            match file.try_lock() {
                Ok(()) => {
                    return Ok(Self {
                        states_dir: canonical_states,
                        rom_sha256,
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

    /// Whether another copy of fn64 currently holds the save-state lock for
    /// `rom_sha256` under `states_dir`. Creates nothing on disk.
    pub fn in_use(states_dir: &Path, rom_sha256: [u8; 32]) -> bool {
        let lock = resolve_lock_path(states_dir, rom_sha256).and_then(File::open);
        // Shared so two concurrent probes never block each other.
        lock.is_ok_and(|lock| matches!(lock.try_lock_shared(), Err(TryLockError::WouldBlock)))
    }

    /// Normalized ROM SHA-256 covered by this lock.
    pub const fn rom_sha256(&self) -> [u8; 32] {
        self.rom_sha256
    }

    /// The slots and Load history of the locked ROM in the locked folder.
    pub fn slots(&self) -> StateSlots {
        StateSlots::new(&self.states_dir, self.rom_sha256)
    }

    /// Open confined slots and Load history for the locked ROM strictly through
    /// pinned directory handles for `<states>/<D>` and `<states>/<D>/undo`.
    /// Fails closed if either directory is a symlink or non-directory.
    pub fn slots_confined(&self) -> Result<StateSlots, StatesLockError> {
        let Some(states_dir) = &self.confined_states_dir else {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "StatesLock was not acquired in confined mode",
            )
            .into());
        };
        let digest = rom_digest_hex(self.rom_sha256);
        let rom_dir = Arc::new(states_dir.open_or_create_subdir(&digest)?);
        let undo_dir = Arc::new(rom_dir.open_or_create_subdir("undo")?);
        Ok(StateSlots::new_confined(
            &self.states_dir,
            self.rom_sha256,
            rom_dir,
            undo_dir,
        ))
    }

    fn acquire_within(
        states_dir: &Path,
        rom_sha256: [u8; 32],
        patience: Duration,
    ) -> Result<Self, StatesLockError> {
        fs::create_dir_all(states_dir)?;
        let lock_path = resolve_lock_path(states_dir, rom_sha256)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?;
        let deadline = Instant::now() + patience;
        loop {
            match file.try_lock() {
                Ok(()) => {
                    return Ok(Self {
                        states_dir: states_dir.to_owned(),
                        rom_sha256,
                        confined_states_dir: None,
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead as _, BufReader, Read as _};
    use std::process::{Command, Stdio};

    const ROM_A: [u8; 32] = [0xAA; 32];
    const ROM_B: [u8; 32] = [0xBB; 32];

    #[test]
    fn one_holder_per_game_within_a_profile() {
        let root = tempfile::tempdir().expect("temp dir");
        let (one, two) = (root.path().join("one"), root.path().join("two"));
        assert!(!StatesLock::in_use(&one, ROM_A));
        assert!(!one.exists(), "probing must not create the states folder");

        let held_a = StatesLock::acquire(&one, ROM_A).expect("first game A");
        assert!(StatesLock::in_use(&one, ROM_A));
        assert!(!StatesLock::in_use(&one, ROM_B));

        // Second copy of the SAME game in the same profile is refused.
        let refused = StatesLock::acquire_within(&one, ROM_A, Duration::ZERO);
        assert!(matches!(refused, Err(StatesLockError::InUse)));

        // A DIFFERENT game in the SAME profile succeeds concurrently.
        let held_b = StatesLock::acquire(&one, ROM_B).expect("different game B on same profile");
        assert!(StatesLock::in_use(&one, ROM_B));
        assert!(matches!(
            StatesLock::acquire_within(&one, ROM_B, Duration::ZERO),
            Err(StatesLockError::InUse)
        ));

        // Same game in another profile succeeds independently.
        let _other_profile = StatesLock::acquire(&two, ROM_A).expect("another profile");

        // Dropping the first holder releases only that game's lock.
        drop(held_a);
        assert!(!StatesLock::in_use(&one, ROM_A));
        assert!(StatesLock::in_use(&one, ROM_B));
        StatesLock::acquire(&one, ROM_A).expect("after release");
        drop(held_b);
        assert!(!StatesLock::in_use(&one, ROM_B));
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_states_and_rom_dirs_share_one_per_game_lock() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().expect("temp dir");
        let real_states = root.path().join("real-states");
        let linked_states = root.path().join("linked-states");
        let profile_two = root.path().join("profile-two-states");
        fs::create_dir_all(&real_states).unwrap();
        fs::create_dir_all(&profile_two).unwrap();
        symlink(&real_states, &linked_states).unwrap();

        let rom_a_hex = rom_digest_hex(ROM_A);
        fs::create_dir_all(real_states.join(&rom_a_hex)).unwrap();
        symlink(real_states.join(&rom_a_hex), profile_two.join(&rom_a_hex)).unwrap();

        let held = StatesLock::acquire(&real_states, ROM_A).unwrap();
        assert!(matches!(
            StatesLock::acquire_within(&linked_states, ROM_A, Duration::ZERO),
            Err(StatesLockError::InUse)
        ));
        assert!(matches!(
            StatesLock::acquire_within(&profile_two, ROM_A, Duration::ZERO),
            Err(StatesLockError::InUse)
        ));
        // A different game in the symlinked profile is unaffected.
        let _other_game = StatesLock::acquire(&profile_two, ROM_B).unwrap();
        drop(held);
        StatesLock::acquire(&profile_two, ROM_A).expect("after release");
    }

    #[test]
    fn a_wait_covers_a_holder_that_is_about_to_exit() {
        let root = tempfile::tempdir().expect("temp dir");
        let held = StatesLock::acquire(root.path(), ROM_A).expect("first");
        let exiting = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(held);
        });
        StatesLock::acquire_within(root.path(), ROM_A, Duration::from_secs(30)).expect("second");
        exiting.join().expect("holder");
    }

    const HOLD: &str = "STATES_LOCK_TEST_HOLD";

    /// Runs itself in a second process, which locks one game and is killed.
    #[test]
    fn a_killed_process_leaves_no_lock_behind() {
        if let Some(directory) = std::env::var_os(HOLD) {
            let _held = StatesLock::acquire(Path::new(&directory), ROM_A).expect("child lock");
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

        // Same game is blocked while the child lives; a different game is not.
        let refused = StatesLock::acquire_within(root.path(), ROM_A, Duration::ZERO);
        assert!(matches!(refused, Err(StatesLockError::InUse)));
        let _other = StatesLock::acquire_within(root.path(), ROM_B, Duration::ZERO)
            .expect("different game must not be blocked by child holding ROM_A");

        child.kill().expect("kill");
        child.wait().expect("wait");
        StatesLock::acquire(root.path(), ROM_A).expect("the dead process holds nothing");
    }
}
