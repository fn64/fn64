//! The home view's ROM shelf: recently booted ROMs, then ROMs found in the
//! profile's `roms` folder, `~/ROMs` and its immediate subfolders. Nothing
//! deeper is searched.

use std::path::{Path, PathBuf};

use crate::profile_paths::ProfilePaths;

const RECENT_LIMIT: usize = 12;
const SHELF_LIMIT: usize = 48;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShelfRom {
    pub path: PathBuf,
    pub title: String,
    pub detail: &'static str,
}

fn recent_file(paths: &ProfilePaths) -> PathBuf {
    paths.roms_dir().with_file_name("recent-roms.json")
}

fn load_recent(file: &Path) -> Vec<PathBuf> {
    let Ok(text) = std::fs::read_to_string(file) else {
        return Vec::new();
    };
    serde_json::from_str(&text).unwrap_or_else(|error| {
        eprintln!(
            "[fn64-shell] ignoring unreadable recent-ROM list {}: {error}",
            file.display()
        );
        Vec::new()
    })
}

/// Move `rom` to the front of the recent list.
pub fn remember(paths: &ProfilePaths, rom: &Path) -> std::io::Result<()> {
    let rom = std::path::absolute(rom)?;
    let file = recent_file(paths);
    let mut recent = load_recent(&file);
    recent.retain(|known| *known != rom);
    recent.insert(0, rom);
    recent.truncate(RECENT_LIMIT);
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(file, serde_json::to_vec_pretty(&recent)?)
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

fn entry(path: PathBuf, detail: &'static str) -> ShelfRom {
    let title = path.file_stem().map_or_else(
        || path.display().to_string(),
        |stem| stem.to_string_lossy().into_owned(),
    );
    ShelfRom {
        path,
        title,
        detail,
    }
}

fn collect(recent: Vec<PathBuf>, folders: &[PathBuf]) -> Vec<ShelfRom> {
    let mut shelf: Vec<ShelfRom> = recent
        .into_iter()
        .filter(|path| path.is_file())
        .map(|path| entry(path, "Recently played"))
        .collect();
    for folder in folders {
        let Ok(listing) = std::fs::read_dir(folder) else {
            continue;
        };
        let mut found: Vec<PathBuf> = listing
            .filter_map(Result::ok)
            .map(|item| item.path())
            .filter(|path| is_rom(path) && path.is_file())
            .collect();
        found.sort();
        for path in found {
            if shelf.iter().all(|known| known.path != path) {
                shelf.push(entry(path, "Found on this Mac"));
            }
        }
    }
    shelf.truncate(SHELF_LIMIT);
    shelf
}

pub fn discover(paths: &ProfilePaths) -> Vec<ShelfRom> {
    collect(load_recent(&recent_file(paths)), &game_folders(paths))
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
        assert_eq!(shelf[0].detail, "Recently played");
    }
}
