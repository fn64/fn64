//! What every fn64 window of a profile has to agree on before it compiles
//! anything: whether a game or a match is being played, and the player's
//! switch for automatic builds.
//!
//! A game holds a shared file lock while it runs, and a match another one. The
//! kernel drops them however the process ends, so a crash cannot leave the
//! profile "playing". The switch is read from `fn64.toml` each time.

use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::aot_policy::Play;
use crate::profile_paths::ProfilePaths;

pub struct ProfileState {
    folder: PathBuf,
    config_file: Option<PathBuf>,
}

/// Held for as long as this process plays.
pub struct Lease {
    _lock: File,
}

/// Tell the other windows that this process starts playing.
pub fn play_begins(knobs: &crate::cli::Knobs) -> Option<Lease> {
    let play = if knobs.netplay.is_some() {
        Play::Match
    } else {
        Play::Solo
    };
    ProfileState::new(&knobs.profile_paths(), None)
        .enter(play)
        .inspect_err(|error| {
            eprintln!("[fn64-shell] other fn64 windows cannot see this game running: {error}");
        })
        .ok()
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

impl ProfileState {
    pub fn new(paths: &ProfilePaths, config_file: Option<PathBuf>) -> Self {
        Self {
            folder: paths.roms_dir().with_file_name(""),
            config_file,
        }
    }

    fn lock_file(&self, play: Play) -> PathBuf {
        self.folder.join(match play {
            Play::Match => "match.lock",
            _ => "playing.lock",
        })
    }

    /// Tell every window that `play` is on until the lease is dropped.
    pub fn enter(&self, play: Play) -> io::Result<Lease> {
        let lock = open(&self.lock_file(play))?;
        // Another process only ever holds it exclusively for an instant.
        lock.lock_shared()?;
        Ok(Lease { _lock: lock })
    }

    /// The most demanding play of any process of the profile, given what this
    /// one does.
    pub fn play(&self, own: Play) -> io::Result<Play> {
        for play in [Play::Match, Play::Solo] {
            if play > own && is_held(&self.lock_file(play))? {
                return Ok(play);
            }
        }
        Ok(own)
    }

    /// The switch for builds nobody asked for.
    pub fn automatic(&self) -> io::Result<bool> {
        self.read_native_bool(
            "automatic",
            None,
            crate::cli::NativeKnobs::default().automatic,
        )
    }

    pub fn set_automatic(&self, on: bool) -> io::Result<()> {
        let none = || io::Error::other("this system has no settings folder");
        crate::cli::save_automatic_native(self.config_file.as_ref().ok_or_else(none)?, on)
    }

    /// Persistent opt-in play-now preference (`[native] play-while-building`).
    pub fn play_while_building(&self) -> io::Result<bool> {
        self.read_native_bool(
            "play-while-building",
            Some("play_while_building"),
            crate::cli::NativeKnobs::default().play_while_building,
        )
    }

    pub fn set_play_while_building(&self, on: bool) -> io::Result<()> {
        let none = || io::Error::other("this system has no settings folder");
        crate::cli::save_play_while_building(self.config_file.as_ref().ok_or_else(none)?, on)
    }

    fn read_native_bool(
        &self,
        key: &str,
        alias: Option<&str>,
        default: bool,
    ) -> io::Result<bool> {
        let text = match self.config_file.as_ref().map(std::fs::read_to_string) {
            Some(Err(error)) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            Some(Ok(text)) => text,
            _ => String::new(),
        };
        let root: toml::Table = toml::from_str(&text).map_err(io::Error::other)?;
        let native = root.get("native");
        let saved = native
            .and_then(|table| table.get(key))
            .or_else(|| alias.and_then(|alt| native.and_then(|table| table.get(alt))));
        Ok(saved.and_then(toml::Value::as_bool).unwrap_or(default))
    }
}

fn is_held(file: &Path) -> io::Result<bool> {
    is_held_after(file, || std::thread::sleep(Duration::from_millis(1)))
}

/// Calls `pause` after each try that finds it held.
fn is_held_after(file: &Path, mut pause: impl FnMut()) -> io::Result<bool> {
    let lock = open(file)?;
    // Two windows looking at the same instant refuse each other; a game
    // refuses every time.
    for _ in 0..3 {
        match lock.try_lock() {
            Ok(()) => return Ok(false),
            Err(TryLockError::WouldBlock) => pause(),
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_profile_is_playing_while_any_process_holds_a_lease_and_a_match_wins() {
        let _alone = crate::TEST_FORKS
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = tempfile::tempdir().unwrap();
        let state = ProfileState::new(&ProfilePaths::resolve(Some(dir.path())), None);
        let play = || state.play(Play::Nothing).unwrap();
        assert_eq!(play(), Play::Nothing);
        let first = state.enter(Play::Solo).unwrap();
        let second = state.enter(Play::Solo).unwrap();
        let game = state.enter(Play::Match).unwrap();
        assert_eq!(play(), Play::Match);
        assert_eq!(state.play(Play::Solo).unwrap(), Play::Match);
        drop(game);
        drop(first);
        assert_eq!(play(), Play::Solo, "one game still runs");
        drop(second);
        assert_eq!(play(), Play::Nothing);
    }

    #[test]
    fn two_windows_looking_at_once_do_not_take_each_other_for_a_game() {
        let _alone = crate::TEST_FORKS
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("playing.lock");
        let other = open(&file).unwrap();
        other.try_lock().unwrap();
        assert!(is_held(&file).unwrap(), "a game does not let go");
        // The other window is inside its own look when this one starts.
        let mut other = Some(other);
        assert!(!is_held_after(&file, || drop(other.take())).unwrap());
    }

    #[test]
    fn the_switch_is_what_the_settings_file_says_now() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("fn64.toml");
        let paths = ProfilePaths::resolve(Some(dir.path()));
        let [one, other] = [(); 2].map(|()| ProfileState::new(&paths, Some(file.clone())));
        assert!(one.automatic().unwrap(), "on by default");
        one.set_automatic(false).unwrap();
        assert!(!other.automatic().unwrap());
        std::fs::write(&file, "native = [").unwrap();
        assert!(other.automatic().is_err());
        assert!(ProfileState::new(&paths, None).set_automatic(true).is_err());
    }

    #[test]
    fn play_while_building_syncs_across_two_windows_of_one_profile() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("fn64.toml");
        let paths = ProfilePaths::resolve(Some(dir.path()));
        let [win_a, win_b] = [(); 2].map(|()| ProfileState::new(&paths, Some(file.clone())));
        assert!(!win_a.play_while_building().unwrap(), "off by default");
        win_a.set_play_while_building(true).unwrap();
        assert!(win_b.play_while_building().unwrap());
        win_b.set_play_while_building(false).unwrap();
        assert!(!win_a.play_while_building().unwrap());
        assert!(ProfileState::new(&paths, None)
            .set_play_while_building(true)
            .is_err());
    }
}
