//! The home view's ROM shelf: recently booted ROMs, then files and folders the
//! player dropped on it, then ROMs found in the profile's `roms` folder, `~/ROMs` and its immediate subfolders. Nothing
//! deeper is searched.

use std::path::{Path, PathBuf};

use crate::aot_policy::Source;
use crate::profile_paths::ProfilePaths;

const RECENT_LIMIT: usize = 12;
const SHELF_LIMIT: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShelfRom {
    pub path: PathBuf,
    pub title: String,
    pub source: Source,
}

impl ShelfRom {
    pub fn detail(&self) -> &'static str {
        match self.source {
            Source::Played => "Recently played",
            Source::Added => "Added by you",
            Source::Found => "Found on this Mac",
        }
    }
}

fn recent_file(paths: &ProfilePaths) -> PathBuf {
    paths.roms_dir().with_file_name("recent-roms.json")
}

/// Files and folders dropped on the home view.
fn added_file(paths: &ProfilePaths) -> PathBuf {
    paths.roms_dir().with_file_name("added-roms.json")
}

/// Native builds the player asked for that fn64 quit before finishing.
fn unfinished_builds_file(paths: &ProfilePaths) -> PathBuf {
    paths
        .roms_dir()
        .with_file_name("unfinished-native-builds.json")
}

fn save_list(file: &Path, list: &[PathBuf]) -> std::io::Result<()> {
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(file, serde_json::to_vec_pretty(list)?)
}

/// Keep dropped files and folders on the shelf.
pub fn add(paths: &ProfilePaths, dropped: &[PathBuf]) -> std::io::Result<()> {
    let file = added_file(paths);
    let mut added = load_list(&file);
    for path in dropped {
        let path = std::path::absolute(path)?;
        if !added.contains(&path) {
            added.push(path);
        }
    }
    save_list(&file, &added)
}

/// The ROMs at `path`: itself, or those in the folder and its immediate
/// subfolders.
pub fn roms_at(path: &Path) -> Vec<PathBuf> {
    if path.is_dir() {
        return with_subfolders(path)
            .iter()
            .flat_map(|folder| roms_in(folder))
            .collect();
    }
    if is_rom(path) && path.is_file() {
        vec![path.to_path_buf()]
    } else {
        Vec::new()
    }
}

fn roms_in(folder: &Path) -> Vec<PathBuf> {
    let Ok(listing) = std::fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = listing
        .filter_map(Result::ok)
        .map(|item| item.path())
        .filter(|path| is_rom(path) && path.is_file())
        .collect();
    found.sort();
    found
}

pub fn save_unfinished_builds(paths: &ProfilePaths, roms: &[PathBuf]) -> std::io::Result<()> {
    save_list(&unfinished_builds_file(paths), roms)
}

/// Add to the saved list, for a process that did not read it.
pub fn add_unfinished_builds(paths: &ProfilePaths, roms: &[PathBuf]) -> std::io::Result<()> {
    if roms.is_empty() {
        return Ok(());
    }
    let mut unfinished = load_unfinished_builds(paths);
    for rom in roms {
        if !unfinished.contains(rom) {
            unfinished.push(rom.clone());
        }
    }
    save_unfinished_builds(paths, &unfinished)
}

pub fn load_unfinished_builds(paths: &ProfilePaths) -> Vec<PathBuf> {
    load_list(&unfinished_builds_file(paths))
}

fn load_list(file: &Path) -> Vec<PathBuf> {
    let Ok(text) = std::fs::read_to_string(file) else {
        return Vec::new();
    };
    serde_json::from_str(&text).unwrap_or_else(|error| {
        eprintln!(
            "[fn64-shell] ignoring unreadable ROM list {}: {error}",
            file.display()
        );
        Vec::new()
    })
}

/// Move `rom` to the front of the recent list.
pub fn remember(paths: &ProfilePaths, rom: &Path) -> std::io::Result<()> {
    let rom = std::path::absolute(rom)?;
    let file = recent_file(paths);
    let mut recent = load_list(&file);
    recent.retain(|known| *known != rom);
    recent.insert(0, rom);
    recent.truncate(RECENT_LIMIT);
    save_list(&file, &recent)
}

fn is_rom(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            fn64_ui::couch::ROM_EXTENSIONS
                .iter()
                .any(|rom| extension.eq_ignore_ascii_case(rom))
        })
}

/// Folders a player can drop ROMs into without a privacy prompt.
pub fn game_folders(paths: &ProfilePaths) -> Vec<PathBuf> {
    let mut folders = vec![paths.roms_dir().to_path_buf()];
    if !paths.is_isolated() {
        if let Some(home) = dirs::home_dir() {
            folders.extend(with_subfolders(&home.join("ROMs")));
        }
    }
    folders
}

fn with_subfolders(folder: &Path) -> Vec<PathBuf> {
    let mut folders: Vec<PathBuf> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|item| item.path())
        .filter(|path| path.is_dir())
        .collect();
    folders.sort();
    folders.insert(0, folder.to_path_buf());
    folders
}

fn entry(path: PathBuf, source: Source) -> ShelfRom {
    let title = path.file_stem().map_or_else(
        || path.display().to_string(),
        |stem| stem.to_string_lossy().into_owned(),
    );
    ShelfRom {
        path,
        title,
        source,
    }
}

fn collect(recent: Vec<PathBuf>, added: Vec<PathBuf>, folders: &[PathBuf]) -> Vec<ShelfRom> {
    let mut shelf: Vec<ShelfRom> = recent
        .into_iter()
        .filter(|path| path.is_file())
        .map(|path| entry(path, Source::Played))
        .collect();
    let added = added
        .iter()
        .flat_map(|path| roms_at(path))
        .map(|path| entry(path, Source::Added));
    let found = folders
        .iter()
        .flat_map(|folder| roms_in(folder))
        .map(|path| entry(path, Source::Found));
    for rom in added.chain(found) {
        if shelf.iter().all(|known| known.path != rom.path) {
            shelf.push(rom);
        }
    }
    shelf.truncate(SHELF_LIMIT);
    shelf
}

pub fn discover(paths: &ProfilePaths) -> Vec<ShelfRom> {
    collect(
        load_list(&recent_file(paths)),
        load_list(&added_file(paths)),
        &game_folders(paths),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_roms_lead_and_folder_finds_follow_without_duplicates() {
        let profile = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(profile.path()));
        std::fs::create_dir_all(paths.roms_dir()).unwrap();
        let [alpha, beta] = ["alpha.z64", "beta.n64"].map(|name| paths.roms_dir().join(name));
        for file in [&alpha, &beta] {
            std::fs::write(file, b"rom").unwrap();
        }
        std::fs::write(paths.roms_dir().join("notes.txt"), b"no").unwrap();

        remember(&paths, &beta).unwrap();
        remember(&paths, &beta).unwrap();

        let shelf = discover(&paths);
        let titles: Vec<_> = shelf.iter().map(|rom| rom.title.as_str()).collect();
        assert_eq!(titles, ["beta", "alpha"]);
        assert_eq!(shelf[0].detail(), "Recently played");
    }

    #[test]
    fn dropped_folders_stay_on_the_shelf_and_reach_one_level_down() {
        let profile = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(profile.path()));
        let games = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(games.path().join("wrestling/deeper")).unwrap();
        let [top, sub, deep, text] = [
            "top.z64",
            "wrestling/sub.v64",
            "wrestling/deeper/deep.z64",
            "a.txt",
        ]
        .map(|name| games.path().join(name));
        for file in [&top, &sub, &deep, &text] {
            std::fs::write(file, b"rom").unwrap();
        }
        assert_eq!(roms_at(games.path()), [top.clone(), sub.clone()]);
        assert_eq!(roms_at(&top), std::slice::from_ref(&top));
        assert!(roms_at(&text).is_empty());

        add(&paths, &[games.path().to_path_buf()]).unwrap();
        add(&paths, &[top.clone(), games.path().to_path_buf()]).unwrap();
        let listed: Vec<_> = discover(&paths).into_iter().map(|rom| rom.path).collect();
        assert_eq!(listed, [top.clone(), sub.clone()]);

        assert!(load_unfinished_builds(&paths).is_empty());
        save_unfinished_builds(&paths, std::slice::from_ref(&top)).unwrap();
        add_unfinished_builds(&paths, &[top.clone(), sub.clone()]).unwrap();
        assert_eq!(load_unfinished_builds(&paths), [top, sub]);
    }
}
