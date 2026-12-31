//! What every fn64 window of a profile has to agree on before it compiles
//! anything: whether a game or a match is being played, and the player's
//! switch for automatic builds.
//!
//! A game holds a shared file lock while it runs, and a match another one. The
//! kernel drops them however the process ends, so a crash cannot leave the
//! profile "playing". The switch is read from `fn64.toml` each time.

use std::fs::{File, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::aot_policy::Play;
use crate::profile_paths::ProfilePaths;

const ONBOARDING_FILE: &str = "onboarding.json";
const CONTINUE_PLAYING_FILE: &str = "continue-playing.json";
const MAX_CONTINUE_RECENTS: usize = 32;

/// Persistent first-launch onboarding preferences for a profile (`#1272`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnboardingState {
    pub ftue_completed: bool,
    pub auto_save_on_exit: bool,
}

impl Default for OnboardingState {
    fn default() -> Self {
        Self {
            ftue_completed: false,
            auto_save_on_exit: true,
        }
    }
}

/// One recently played ROM entry backing the Continue Playing hero (`#1257`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContinuePlayingEntry {
    pub rom_path: PathBuf,
    pub game_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_sha256: Option<String>,
    pub title: String,
    pub last_played_epoch_secs: u64,
    pub has_auto_save: bool,
}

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
            folder: paths.saves_dir().with_file_name(""),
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

    /// Persistent bounded build queue concurrency (`[native] concurrency`:
    /// `"auto"`, `"1"`, or `"2"`).
    pub fn build_concurrency(&self) -> io::Result<fn64_ui::couch::BuildConcurrency> {
        let text = match self.config_file.as_ref().map(std::fs::read_to_string) {
            Some(Err(error)) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            Some(Ok(text)) => text,
            _ => String::new(),
        };
        let root: toml::Table = toml::from_str(&text).map_err(io::Error::other)?;
        let Some(saved) = root.get("native").and_then(|table| table.get("concurrency")) else {
            return Ok(crate::cli::NativeKnobs::default().concurrency);
        };
        if let Some(raw) = saved.as_str() {
            return fn64_ui::couch::BuildConcurrency::from_toml_token(raw).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid [native] concurrency {raw:?}"),
                )
            });
        }
        if let Some(num) = saved.as_integer() {
            return match num {
                1 => Ok(fn64_ui::couch::BuildConcurrency::One),
                2 => Ok(fn64_ui::couch::BuildConcurrency::Two),
                _ => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid [native] concurrency {num}"),
                )),
            };
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid [native] concurrency value",
        ))
    }

    pub fn set_build_concurrency(
        &self,
        concurrency: fn64_ui::couch::BuildConcurrency,
    ) -> io::Result<()> {
        let none = || io::Error::other("this system has no settings folder");
        crate::cli::save_build_concurrency(
            self.config_file.as_ref().ok_or_else(none)?,
            concurrency,
        )
    }

    /// Read persistent FTUE onboarding state (`#1272`). Defaults to incomplete
    /// with `auto_save_on_exit = true` on a fresh or corrupt profile file so
    /// subsequent writes self-heal cleanly.
    pub fn onboarding_state(&self) -> io::Result<OnboardingState> {
        let path = self.folder.join(ONBOARDING_FILE);
        match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str(&text) {
                Ok(state) => Ok(state),
                Err(err) => {
                    eprintln!(
                        "[fn64-shell] ignoring corrupt onboarding file {}: {err}",
                        path.display()
                    );
                    Ok(OnboardingState::default())
                }
            },
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(OnboardingState::default()),
            Err(err) => Err(err),
        }
    }

    /// Whether first-launch FTUE has already been completed or skipped.
    pub fn ftue_completed(&self) -> io::Result<bool> {
        Ok(self.onboarding_state()?.ftue_completed)
    }

    /// Whether FTUE should open automatically on cold launch:
    /// `!profile.ftue_completed && indexed_game_count == 0`.
    pub fn should_show_ftue(&self, indexed_game_count: usize) -> io::Result<bool> {
        Ok(!self.ftue_completed()? && indexed_game_count == 0)
    }

    /// Persist completion or skip of the 3-step FTUE flow.
    pub fn set_ftue_completed(&self, completed: bool) -> io::Result<()> {
        let mut state = self.onboarding_state()?;
        state.ftue_completed = completed;
        write_json_atomic(&self.folder.join(ONBOARDING_FILE), &state)
    }

    /// Persistent `Auto-Save on Exit` preference surfaced in FTUE Step 03.
    pub fn auto_save_on_exit(&self) -> io::Result<bool> {
        Ok(self.onboarding_state()?.auto_save_on_exit)
    }

    /// Update the `Auto-Save on Exit` preference atomically.
    pub fn set_auto_save_on_exit(&self, on: bool) -> io::Result<()> {
        let mut state = self.onboarding_state()?;
        state.auto_save_on_exit = on;
        write_json_atomic(&self.folder.join(ONBOARDING_FILE), &state)
    }

    /// Record a game launch for the Continue Playing hero (`#1257`), ordering
    /// most-recently-played first and deduplicating by source identity and path.
    pub fn record_game_played(
        &self,
        rom_path: &Path,
        canonical_sha256: Option<&str>,
        title: &str,
        has_auto_save: bool,
    ) -> io::Result<()> {
        let epoch_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.record_game_played_at(rom_path, canonical_sha256, title, has_auto_save, epoch_secs)
    }

    /// Deterministic timestamp variant of [`Self::record_game_played`].
    pub fn record_game_played_at(
        &self,
        rom_path: &Path,
        canonical_sha256: Option<&str>,
        title: &str,
        has_auto_save: bool,
        last_played_epoch_secs: u64,
    ) -> io::Result<()> {
        let mut entries = self.continue_playing_recents()?;
        let normalized = rom_path.to_path_buf();
        entries.retain(|entry| {
            entry.rom_path != normalized
                && (canonical_sha256.is_none()
                    || entry.canonical_sha256.as_deref() != canonical_sha256)
        });
        entries.insert(
            0,
            ContinuePlayingEntry {
                canonical_sha256: canonical_sha256.map(str::to_owned),
                game_id: normalized.to_string_lossy().into_owned(),
                rom_path: normalized,
                title: title.to_owned(),
                last_played_epoch_secs,
                has_auto_save,
            },
        );
        entries.truncate(MAX_CONTINUE_RECENTS);
        write_json_atomic(&self.folder.join(CONTINUE_PLAYING_FILE), &entries)
    }

    /// Return recorded Continue Playing recents ordered most-recent-first.
    /// Falls back cleanly to an empty list when the file is missing or corrupt.
    pub fn continue_playing_recents(&self) -> io::Result<Vec<ContinuePlayingEntry>> {
        let path = self.folder.join(CONTINUE_PLAYING_FILE);
        match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str(&text) {
                Ok(entries) => Ok(entries),
                Err(err) => {
                    eprintln!(
                        "[fn64-shell] ignoring corrupt continue-playing file {}: {err}",
                        path.display()
                    );
                    Ok(Vec::new())
                }
            },
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(err) => Err(err),
        }
    }

    /// Return the most recently played ROM that is currently available on disk,
    /// skipping disconnected drives so the hero always defaults to a playable game.
    #[cfg(test)]
    pub fn continue_playing_candidate(&self) -> io::Result<Option<ContinuePlayingEntry>> {
        let recents = self.continue_playing_recents()?;
        Ok(recents.into_iter().find(|entry| entry.rom_path.is_file()))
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

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_vec_pretty(value)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    {
        let mut file = File::create(&tmp)?;
        file.write_all(&body)?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, path)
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
        assert!(!win_a.play_while_building().unwrap(), "off by default (Build-First)");
        win_a.set_play_while_building(true).unwrap();
        assert!(win_b.play_while_building().unwrap());
        win_b.set_play_while_building(false).unwrap();
        assert!(!win_a.play_while_building().unwrap());
        assert!(ProfileState::new(&paths, None)
            .set_play_while_building(true)
            .is_err());
    }

    #[test]
    fn build_concurrency_syncs_across_two_windows_of_one_profile() {
        use fn64_ui::couch::BuildConcurrency;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("fn64.toml");
        let paths = ProfilePaths::resolve(Some(dir.path()));
        let [win_a, win_b] = [(); 2].map(|()| ProfileState::new(&paths, Some(file.clone())));
        assert_eq!(win_a.build_concurrency().unwrap(), BuildConcurrency::Auto);

        for mode in [
            BuildConcurrency::One,
            BuildConcurrency::Two,
            BuildConcurrency::Auto,
        ] {
            win_a.set_build_concurrency(mode).unwrap();
            assert_eq!(win_b.build_concurrency().unwrap(), mode);
        }

        // Integer shorthand written manually to fn64.toml is also accepted.
        std::fs::write(&file, "[native]\nconcurrency = 2\n").unwrap();
        assert_eq!(win_b.build_concurrency().unwrap(), BuildConcurrency::Two);

        // Invalid values return an error instead of silently clobbering.
        std::fs::write(&file, "[native]\nconcurrency = 9\n").unwrap();
        assert!(win_b.build_concurrency().is_err());

        assert!(ProfileState::new(&paths, None)
            .set_build_concurrency(BuildConcurrency::One)
            .is_err());
    }

    #[test]
    fn ftue_onboarding_persists_completion_and_auto_save_on_exit() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(dir.path()));
        let state = ProfileState::new(&paths, None);

        // Fresh profile with 0 games triggers FTUE and defaults auto-save ON.
        assert!(!state.ftue_completed().unwrap());
        assert!(state.should_show_ftue(0).unwrap());
        assert!(!state.should_show_ftue(2).unwrap());
        assert!(state.auto_save_on_exit().unwrap());

        state.set_auto_save_on_exit(false).unwrap();
        assert!(!state.auto_save_on_exit().unwrap());
        assert!(!state.ftue_completed().unwrap());

        // Completing or skipping FTUE persists across fresh ProfileState handles.
        state.set_ftue_completed(true).unwrap();
        let reloaded = ProfileState::new(&paths, None);
        assert!(reloaded.ftue_completed().unwrap());
        assert!(!reloaded.should_show_ftue(0).unwrap());
        assert!(!reloaded.auto_save_on_exit().unwrap());
    }

    #[test]
    fn continue_playing_recents_order_deduplicate_and_skip_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(dir.path()));
        let state = ProfileState::new(&paths, None);

        let rom_a = dir.path().join("alpenglow.z64");
        let rom_b = dir.path().join("starlight.z64");
        std::fs::write(&rom_a, b"rom-a").unwrap();
        std::fs::write(&rom_b, b"rom-b").unwrap();

        state
            .record_game_played_at(&rom_a, None, "Alpenglow GP", true, 1000)
            .unwrap();
        state
            .record_game_played_at(&rom_b, None, "Starlight Harbor", false, 2000)
            .unwrap();
        // Re-playing A moves it back to the top without duplicating.
        state
            .record_game_played_at(&rom_a, None, "Alpenglow GP", true, 3000)
            .unwrap();

        let recents = state.continue_playing_recents().unwrap();
        assert_eq!(recents.len(), 2);
        assert_eq!(recents[0].title, "Alpenglow GP");
        assert_eq!(recents[0].last_played_epoch_secs, 3000);
        assert!(recents[0].has_auto_save);
        assert_eq!(recents[1].title, "Starlight Harbor");

        // Top available candidate is Alpenglow GP.
        let candidate = state.continue_playing_candidate().unwrap().unwrap();
        assert_eq!(candidate.title, "Alpenglow GP");

        // If Alpenglow GP's drive disconnects, candidate falls back cleanly to Starlight Harbor.
        std::fs::remove_file(&rom_a).unwrap();
        let fallback = state.continue_playing_candidate().unwrap().unwrap();
        assert_eq!(fallback.title, "Starlight Harbor");
    }

    #[test]
    fn corrupt_onboarding_and_continue_playing_json_fall_back_and_self_heal() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(dir.path()));
        let state = ProfileState::new(&paths, None);

        let folder = paths.roms_dir().with_file_name("");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(ONBOARDING_FILE), "{corrupt json").unwrap();
        std::fs::write(folder.join(CONTINUE_PLAYING_FILE), "[not valid").unwrap();

        // Corrupt files fall back cleanly to defaults instead of erroring.
        assert!(!state.ftue_completed().unwrap());
        assert!(state.auto_save_on_exit().unwrap());
        assert!(state.continue_playing_recents().unwrap().is_empty());
        assert!(state.continue_playing_candidate().unwrap().is_none());

        // Setters overwrite atomically and self-heal.
        state.set_ftue_completed(true).unwrap();
        state.set_auto_save_on_exit(false).unwrap();
        let rom = dir.path().join("cinder.z64");
        std::fs::write(&rom, b"rom").unwrap();
        state
            .record_game_played_at(&rom, None, "Cinder Vale", true, 5000)
            .unwrap();

        let reloaded = ProfileState::new(&paths, None);
        assert!(reloaded.ftue_completed().unwrap());
        assert!(!reloaded.auto_save_on_exit().unwrap());
        let candidate = reloaded.continue_playing_candidate().unwrap().unwrap();
        assert_eq!(candidate.title, "Cinder Vale");
    }
}
