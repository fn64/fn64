//! One writer per cartridge save: a game that has a `.sav` file holds its lock
//! from before the save is read or created until the process ends.
//!
//! The lock file is beside the save itself, after every link has been followed.
//! So two profiles whose save folders or files lead to one save share its lock,
//! which one beside a profile's own locks would miss.

use std::ffi::OsString;
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::cartridge_file::destination;
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
use crate::cartridge_file::follow;

pub const IN_USE: &str = "This game is already open in another window.";

/// How long to wait for another holder: a window that is just closing, or on
/// Windows the process that this one replaces, which ends after this one starts.
const PATIENCE: Duration = Duration::from_secs(3);

#[derive(Debug, thiserror::Error)]
pub enum SaveLockError {
    #[error("{IN_USE}")]
    InUse,
    #[error("cannot lock the save file: {0}")]
    Io(#[from] io::Error),
}

/// The right to write one cartridge save.
///
/// The operating system owns the lock and releases it when the process ends in
/// any way. The lock file itself means nothing and is never deleted: a process
/// could be about to lock it.
#[derive(Debug)]
pub struct SaveLock {
    save: PathBuf,
    _file: File,
}

impl SaveLock {
    /// For the save at `path`, which may be a link and need not exist.
    pub fn acquire(path: &Path) -> Result<Self, SaveLockError> {
        Self::acquire_within(path, PATIENCE)
    }

    /// Where the save really is.
    pub fn save(&self) -> &Path {
        &self.save
    }

    fn acquire_within(path: &Path, patience: Duration) -> Result<Self, SaveLockError> {
        let save = destination(path)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_file(&save))?;
        let deadline = Instant::now() + patience;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { save, _file: file }),
                Err(TryLockError::Error(error)) => return Err(error.into()),
                Err(TryLockError::WouldBlock) if Instant::now() >= deadline => {
                    return Err(SaveLockError::InUse)
                }
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }
}

/// Whether a game has the save at `path` now. Only to tell the player before a
/// window closes for it: the game that starts takes the lock itself.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
pub fn in_use(path: &Path) -> bool {
    let lock = follow(path).and_then(|save| File::open(lock_file(&save)));
    // Shared, so that two windows that ask at once do not find each other.
    lock.is_ok_and(|lock| matches!(lock.try_lock_shared(), Err(TryLockError::WouldBlock)))
}

fn lock_file(save: &Path) -> PathBuf {
    let mut name = OsString::from(save);
    name.push(".lock");
    name.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller_pak::tests::once_released;

    /// A child that another test forks holds a dropped lock until its exec.
    fn acquire(path: &Path) -> SaveLock {
        let lock = || SaveLock::acquire_within(path, Duration::ZERO);
        once_released(lock, |lock| matches!(lock, Err(SaveLockError::InUse))).unwrap()
    }

    fn refused(path: &Path) -> bool {
        let lock = SaveLock::acquire_within(path, Duration::ZERO);
        matches!(lock, Err(SaveLockError::InUse))
    }

    #[test]
    fn one_holder_per_save_which_the_lock_never_touches() {
        let root = tempfile::tempdir().unwrap();
        let [one, two] = ["one.sav", "two.sav"].map(|name| root.path().join("saves").join(name));
        assert!(!in_use(&one));
        assert!(!root.path().join("saves").exists(), "asking makes nothing");
        let held = SaveLock::acquire(&one).unwrap();
        assert!(!one.exists(), "locked before it is created");
        std::fs::write(&one, "a save").unwrap();
        assert!(refused(&one) && in_use(&one));
        assert!(!in_use(&two), "it has never been locked");
        drop(acquire(&two));
        drop(held);
        assert_eq!(acquire(&one).save(), std::fs::canonicalize(&one).unwrap());
        assert_eq!(std::fs::read(&one).unwrap(), b"a save");
        assert!(!once_released(|| in_use(&one), |in_use| *in_use));
    }

    #[cfg(unix)]
    #[test]
    fn every_path_to_a_save_has_the_same_lock() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let [real, folder, files] = ["real", "folder", "files"].map(|name| root.path().join(name));
        for folder in [&real, &files] {
            std::fs::create_dir(folder).unwrap();
        }
        symlink("real", &folder).unwrap();
        symlink("../folder/a.sav", files.join("b.sav")).unwrap();
        for exists in [false, true] {
            if exists {
                std::fs::write(real.join("a.sav"), "").unwrap();
            }
            let paths = [
                real.join("a.sav"),
                folder.join("a.sav"),
                files.join("b.sav"),
            ];
            for held in &paths {
                let _lock = acquire(held);
                for path in &paths {
                    assert!(refused(path) && in_use(path), "{held:?}, {path:?}");
                }
            }
        }
        let made = std::fs::read_dir(files).unwrap().count();
        assert_eq!(made, 1, "only the link");
    }

    #[test]
    fn a_wait_covers_a_holder_that_is_about_to_exit() {
        let root = tempfile::tempdir().unwrap();
        let save = root.path().join("a.sav");
        let held = SaveLock::acquire(&save).unwrap();
        let exiting = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(held);
        });
        SaveLock::acquire(&save).unwrap();
        exiting.join().unwrap();
    }

    #[test]
    fn a_save_that_cannot_be_locked_is_not_in_use() {
        let root = tempfile::tempdir().unwrap();
        let save = root.path().join("a.sav");
        std::fs::create_dir(lock_file(&save)).unwrap();
        assert!(matches!(
            SaveLock::acquire(&save),
            Err(SaveLockError::Io(_))
        ));
        assert!(!in_use(&save));
    }
}
