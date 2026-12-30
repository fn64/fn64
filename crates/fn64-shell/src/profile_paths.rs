//! Profile directory isolation (`--profile-dir <DIR>`).
//!
//! When `--profile-dir <DIR>` is supplied, every mutable per-user file
//! (`fn64.toml`, `video.toml`, `input.toml`, saves, and cached ROMs) lives
//! strictly under `<DIR>`, never reading or modifying the host user's default
//! config/data directories. This isolates multi-process netplay tests and
//! parallel QA runs on one machine.

use std::path::{Path, PathBuf};

/// Resolved directories for one fn64 user profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfilePaths {
    /// True when constructed from an explicit `--profile-dir`.
    isolated: bool,
    config_dir: Option<PathBuf>,
    saves_dir: PathBuf,
    roms_dir: PathBuf,
    library_isolated: bool,
}

impl ProfilePaths {
    /// Resolve paths for the live process. When `profile_dir` is `Some(dir)`,
    /// all config, save, and ROM storage is isolated strictly inside `dir`.
    pub fn resolve(profile_dir: Option<&Path>) -> Self {
        let data = dirs::data_dir();
        #[cfg(windows)]
        let data = data.or_else(|| Some(crate::windows_startup::launch_dir().join(".fn64")));
        Self::resolve_with_platform_dirs(profile_dir, dirs::config_dir(), data)
    }

    /// The window receives the isolated profile's config subdirectory only.
    pub fn from_config_override(config: Option<&Path>) -> Self {
        Self::resolve(config.map(|dir| dir.parent().expect("isolated config has a profile root")))
    }

    /// Pure constructor taking platform dirs explicitly so tests never touch
    /// the developer's home directory.
    pub fn resolve_with_platform_dirs(
        profile_dir: Option<&Path>,
        platform_config_dir: Option<PathBuf>,
        platform_data_dir: Option<PathBuf>,
    ) -> Self {
        if let Some(root) = profile_dir {
            return Self {
                isolated: true,
                config_dir: Some(root.join("config")),
                saves_dir: root.join("saves"),
                roms_dir: root.join("roms"),
                library_isolated: true,
            };
        }
        let config_dir = platform_config_dir.map(|d| d.join("fn64"));
        let data_root = platform_data_dir
            .map(|d| d.join("fn64"))
            .unwrap_or_else(|| PathBuf::from(".fn64"));
        Self {
            isolated: false,
            config_dir,
            saves_dir: data_root.join("saves"),
            roms_dir: data_root.join("roms"),
            library_isolated: false,
        }
    }

    pub fn is_isolated(&self) -> bool {
        self.isolated
    }

    pub fn config_dir(&self) -> Option<&Path> {
        self.config_dir.as_deref()
    }

    pub fn fn64_toml_path(&self) -> Option<PathBuf> {
        Some(self.config_dir.as_ref()?.join("fn64.toml"))
    }

    pub fn video_toml_path(&self) -> Option<PathBuf> {
        Some(self.config_dir.as_ref()?.join("video.toml"))
    }

    pub fn input_toml_path(&self) -> Option<PathBuf> {
        Some(self.config_dir.as_ref()?.join("input.toml"))
    }

    pub fn saves_dir(&self) -> &Path {
        &self.saves_dir
    }

    /// Set up the profile, when the app starts. Nothing later makes this folder
    /// for a game: gone by then, it is on a disk that went away, and a new one
    /// would start a second, blank history.
    pub fn create_saves_dir(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.saves_dir)
    }

    /// Whether a game that starts now may use the saves folder, which it creates
    /// only if it was started by hand: see [`Self::create_saves_dir`].
    pub fn has_saves_dir(&self, knobs: &crate::cli::Knobs) -> std::io::Result<()> {
        if knobs.players_game && !self.saves_dir.is_dir() {
            let missing = std::io::ErrorKind::NotFound;
            return Err(std::io::Error::new(missing, "the saves folder is missing"));
        }
        Ok(())
    }

    /// The saves folder for a game that starts now. A game the app starts has
    /// its profile already, see [`Self::create_saves_dir`]. One started by hand
    /// may be the first. `keeps_nothing`: a capture or a flight replay.
    pub fn saves_dir_at_game_start(
        &self,
        knobs: &crate::cli::Knobs,
        keeps_nothing: bool,
    ) -> &Path {
        if !keeps_nothing && !knobs.players_game {
            if let Err(error) = self.create_saves_dir() {
                eprintln!(
                    "[fn64-shell] cannot make the saves folder {}: {error}",
                    self.saves_dir.display()
                );
            }
        }
        &self.saves_dir
    }

    pub fn roms_dir(&self) -> &Path {
        &self.roms_dir
    }

    /// Save states: `<data_dir>/fn64/states/<rom-digest>/`.
    pub fn states_dir(&self) -> PathBuf {
        self.saves_dir.with_file_name("states")
    }

    /// Offline per-ROM GameShark rules directory: `<data_dir>/fn64/cheats/`.
    pub fn cheats_dir(&self) -> PathBuf {
        self.saves_dir.with_file_name("cheats")
    }

    /// Offline per-ROM GameShark rules file: `<data_dir>/fn64/cheats/<rom-digest>.gs`.
    pub fn offline_cheats_file(&self, rom_sha256: &str) -> PathBuf {
        self.cheats_dir().join(format!("{rom_sha256}.gs"))
    }

    /// Natively compiled games. Private: they contain code derived from the
    /// user's ROMs.
    pub fn aot_cache_dir(&self) -> PathBuf {
        self.roms_dir.with_file_name("aot-cache")
    }

    /// Prebuilt engines, one folder per revision, that compile those games.
    pub fn aot_engine_dir(&self) -> PathBuf {
        self.roms_dir.with_file_name("aot-engine")
    }

    pub fn library_isolated(&self) -> bool {
        self.library_isolated
    }

    /// A native build wait can reopen Home with the pinned player's paths.
    /// The player registry always lives next to the shared games directory.
    pub fn household(&self) -> Self {
        if self.roms_dir.parent() == self.saves_dir.parent() {
            self.clone()
        } else if self.library_isolated {
            Self::resolve(self.roms_dir.parent())
        } else {
            Self::resolve(None)
        }
    }

    pub fn player(&self, root: &Path) -> Self {
        Self {
            roms_dir: self.roms_dir.clone(),
            library_isolated: self.library_isolated,
            ..Self::resolve(Some(root))
        }
    }

    pub fn bug_reports_dir(&self) -> PathBuf {
        self.saves_dir
            .parent()
            .unwrap_or(&self.saves_dir)
            .join("bug-reports")
    }

    /// Root directory for Presentation-only HD texture packs and dumps:
    /// `<data_dir>/fn64/textures` (or `<profile_dir>/textures` when isolated).
    pub fn textures_dir(&self) -> PathBuf {
        self.saves_dir
            .parent()
            .unwrap_or(&self.saves_dir)
            .join("textures")
    }

    /// Root directory for Presentation-only custom audio packs (OGG/FLAC/WAV):
    /// `<data_dir>/fn64/audio` (or `<profile_dir>/audio` when isolated).
    pub fn audio_packs_dir(&self) -> PathBuf {
        self.saves_dir
            .parent()
            .unwrap_or(&self.saves_dir)
            .join("audio")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_dir_isolates_config_saves_and_roms_from_platform_dirs() {
        let paths = ProfilePaths::resolve_with_platform_dirs(
            Some(Path::new("/tmp/peer-a")),
            Some(PathBuf::from("/Users/dev/Library/Application Support")),
            Some(PathBuf::from("/Users/dev/Library/Application Support")),
        );
        assert!(paths.is_isolated());
        assert_eq!(paths.config_dir(), Some(Path::new("/tmp/peer-a/config")));
        assert_eq!(
            paths.fn64_toml_path(),
            Some(PathBuf::from("/tmp/peer-a/config/fn64.toml"))
        );
        assert_eq!(
            paths.video_toml_path(),
            Some(PathBuf::from("/tmp/peer-a/config/video.toml"))
        );
        assert_eq!(
            paths.input_toml_path(),
            Some(PathBuf::from("/tmp/peer-a/config/input.toml"))
        );
        assert_eq!(paths.saves_dir(), Path::new("/tmp/peer-a/saves"));
        assert_eq!(paths.roms_dir(), Path::new("/tmp/peer-a/roms"));
        assert_eq!(paths.textures_dir(), Path::new("/tmp/peer-a/textures"));
        assert_eq!(paths.audio_packs_dir(), Path::new("/tmp/peer-a/audio"));
    }

    #[test]
    fn default_profile_uses_platform_config_and_data_dirs_with_relative_fallback() {
        let std_paths = ProfilePaths::resolve_with_platform_dirs(
            None,
            Some(PathBuf::from("/home/p/.config")),
            Some(PathBuf::from("/home/p/.local/share")),
        );
        assert!(!std_paths.is_isolated());
        assert_eq!(
            std_paths.config_dir(),
            Some(Path::new("/home/p/.config/fn64"))
        );
        assert_eq!(
            std_paths.saves_dir(),
            Path::new("/home/p/.local/share/fn64/saves")
        );
        assert_eq!(
            std_paths.roms_dir(),
            Path::new("/home/p/.local/share/fn64/roms")
        );
        assert_eq!(
            std_paths.textures_dir(),
            Path::new("/home/p/.local/share/fn64/textures")
        );
        assert_eq!(
            std_paths.audio_packs_dir(),
            Path::new("/home/p/.local/share/fn64/audio")
        );

        let headless = ProfilePaths::resolve_with_platform_dirs(None, None, None);
        assert_eq!(headless.config_dir(), None);
        assert_eq!(headless.saves_dir(), Path::new(".fn64/saves"));
        assert_eq!(headless.roms_dir(), Path::new(".fn64/roms"));
        assert_eq!(headless.textures_dir(), Path::new(".fn64/textures"));
        assert_eq!(headless.audio_packs_dir(), Path::new(".fn64/audio"));
    }
}
