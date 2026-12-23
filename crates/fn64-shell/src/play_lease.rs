//! Tells every fn64 process of a profile whether a game is being played.
//!
//! A running game holds a shared file lock. The kernel drops it however the
//! game ends, so a crash cannot leave the profile "playing".

use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

use crate::profile_paths::ProfilePaths;

/// Held for as long as a game runs in this process.
pub struct PlayLease {
    _lock: File,
}

fn open(file: &Path) -> io::Result<File> {
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(file)
}

impl PlayLease {
    pub fn take(paths: &ProfilePaths) -> io::Result<Self> {
        let lock = open(&lease_file(paths))?;
        // Another process only ever holds it exclusively for an instant.
        lock.lock_shared()?;
        Ok(Self { _lock: lock })
    }
}

pub fn lease_file(paths: &ProfilePaths) -> PathBuf {
    paths.roms_dir().with_file_name("playing.lock")
}

/// Whether any process holds a [`PlayLease`] on `file`.
pub fn is_held(file: &Path) -> io::Result<bool> {
    match open(file)?.try_lock() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_profile_is_playing_while_any_game_holds_the_lease() {
        let _alone = crate::TEST_FORKS
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(dir.path()));
        let file = lease_file(&paths);
        assert!(!is_held(&file).unwrap());
        let first = PlayLease::take(&paths).unwrap();
        let second = PlayLease::take(&paths).unwrap();
        assert!(is_held(&file).unwrap());
        drop(first);
        assert!(is_held(&file).unwrap(), "another game is still running");
        drop(second);
        assert!(!is_held(&file).unwrap());
    }
}
