//! The home view's ROM shelf: recently booted ROMs, then files and folders the
//! player dropped on it, then ROMs found in the profile's `roms` folder, `~/ROMs` and its immediate subfolders. Nothing
//! deeper is searched.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::aot_manager::Shelved;
use crate::aot_policy::Source;
use crate::profile_paths::ProfilePaths;

/// How many games the shelf shows as recently played, and in all.
const RECENT_LIMIT: usize = 12;
const SHELF_LIMIT: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShelfRom {
    pub path: PathBuf,
    pub title: String,
    pub source: Source,
    /// Minimal path context added when another shelf entry shares `title`.
    pub disambiguator: Option<String>,
    /// `false` when a remembered or explicitly added ROM path is currently
    /// unreachable (e.g. disconnected external drive or moved file).
    pub available: bool,
}

impl ShelfRom {
    pub fn source_label(&self) -> &'static str {
        match self.source {
            Source::Played => "Recently played",
            Source::Added => "Added by you",
            Source::Found => "Found on this Mac",
        }
    }

    pub fn is_recent(&self) -> bool {
        self.source == Source::Played
    }

    pub fn detail(&self) -> Cow<'static, str> {
        let base = self.source_label();
        match (self.disambiguator.as_deref(), self.available) {
            (None, true) => Cow::Borrowed(base),
            (Some(tag), true) => Cow::Owned(format!("{base} · {tag}")),
            (None, false) => Cow::Owned(format!("{base} · Path unavailable")),
            (Some(tag), false) => Cow::Owned(format!("{base} · {tag} · Path unavailable")),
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

/// Move `rom` to the front of the list of played games.
pub fn remember(paths: &ProfilePaths, rom: &Path) -> std::io::Result<()> {
    let rom = std::path::absolute(rom)?;
    let file = recent_file(paths);
    let mut recent = load_list(&file);
    recent.retain(|known| *known != rom);
    recent.insert(0, rom);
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

fn entry(path: PathBuf, source: Source, available: bool) -> ShelfRom {
    let title = crate::display_title::title_from_path(&path);
    ShelfRom {
        path,
        title,
        source,
        disambiguator: None,
        available,
    }
}

/// Assign minimal unique path tags to shelf entries that share a cleaned title
/// (case-insensitively), so duplicate names remain distinguishable without
/// cluttering unique titles.
fn disambiguate(shelf: &mut [ShelfRom]) {
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, rom) in shelf.iter().enumerate() {
        groups
            .entry(rom.title.to_ascii_lowercase())
            .or_default()
            .push(index);
    }
    for indices in groups.into_values() {
        if indices.len() < 2 {
            continue;
        }
        // Check if file names alone distinguish every entry in this duplicate group.
        let file_names: Vec<String> = indices
            .iter()
            .map(|&idx| {
                shelf[idx]
                    .path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| shelf[idx].path.display().to_string())
            })
            .collect();
        let unique_names: HashSet<String> = file_names
            .iter()
            .map(|name| name.to_ascii_lowercase())
            .collect();
        if unique_names.len() == indices.len() {
            for (&idx, name) in indices.iter().zip(file_names) {
                shelf[idx].disambiguator = Some(name);
            }
            continue;
        }
        // Otherwise include the shortest trailing path suffix that is unique.
        let components: Vec<Vec<String>> = indices
            .iter()
            .map(|&idx| {
                shelf[idx]
                    .path
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect()
            })
            .collect();
        let max_depth = components.iter().map(Vec::len).max().unwrap_or(1);
        for (slot, &idx) in indices.iter().enumerate() {
            let comps = &components[slot];
            let mut chosen = None;
            for depth in 2..=max_depth.min(comps.len()) {
                let candidate = comps[comps.len() - depth..].join("/");
                let collides = components.iter().enumerate().any(|(other_slot, other)| {
                    other_slot != slot
                        && other.len() >= depth
                        && other[other.len() - depth..]
                            .join("/")
                            .eq_ignore_ascii_case(&candidate)
                });
                if !collides {
                    chosen = Some(candidate);
                    break;
                }
            }
            shelf[idx].disambiguator =
                Some(chosen.unwrap_or_else(|| shelf[idx].path.display().to_string()));
        }
    }
}

fn added_entries(path: &Path) -> Vec<ShelfRom> {
    if path.is_dir() {
        return with_subfolders(path)
            .iter()
            .flat_map(|folder| roms_in(folder))
            .map(|rom| entry(rom, Source::Added, true))
            .collect();
    }
    if is_rom(path) {
        return vec![entry(path.to_path_buf(), Source::Added, path.is_file())];
    }
    // A disconnected folder path cannot be enumerated, so skip it cleanly.
    Vec::new()
}

fn collect(recent: Vec<PathBuf>, added: Vec<PathBuf>, folders: &[PathBuf]) -> Vec<ShelfRom> {
    let mut shelf: Vec<ShelfRom> = Vec::new();
    let mut known: HashSet<PathBuf> = HashSet::new();
    for path in recent {
        if known.insert(path.clone()) {
            let available = path.is_file();
            shelf.push(entry(path, Source::Played, available));
        }
    }
    let added = added.iter().flat_map(|path| added_entries(path));
    let found = folders
        .iter()
        .flat_map(|folder| roms_in(folder))
        .map(|path| entry(path, Source::Found, true));
    for rom in added.chain(found) {
        if known.insert(rom.path.clone()) {
            shelf.push(rom);
        }
    }
    disambiguate(&mut shelf);
    shelf
}

fn library(paths: &ProfilePaths, played: usize) -> Vec<ShelfRom> {
    let mut recent = load_list(&recent_file(paths));
    recent.truncate(played);
    collect(recent, load_list(&added_file(paths)), &game_folders(paths))
}

pub fn discover(paths: &ProfilePaths) -> Vec<ShelfRom> {
    let mut shelf = library(paths, RECENT_LIMIT);
    shelf.truncate(SHELF_LIMIT);
    // Re-run disambiguation after truncation so a truncated entry never leaves
    // a surviving unique title with an unnecessary disambiguator.
    for rom in &mut shelf {
        rom.disambiguator = None;
    }
    disambiguate(&mut shelf);
    shelf
}

/// The games to consider for native builds: every reachable played or added
/// game, however many the shelf shows, and the reachable found ones it has
/// room for. Disconnected paths and unshown played history past `RECENT_LIMIT`
/// never consume the `SHELF_LIMIT` budget for reachable discovered games.
pub fn build_candidates(paths: &ProfilePaths) -> Vec<Shelved> {
    let mut played_counted = 0usize;
    let mut shelf_slots_used = 0usize;
    library(paths, usize::MAX)
        .into_iter()
        .filter(|rom| rom.available)
        .filter(|rom| match rom.source {
            Source::Played => {
                if played_counted < RECENT_LIMIT {
                    played_counted += 1;
                    shelf_slots_used += 1;
                }
                true
            }
            Source::Added => {
                shelf_slots_used += 1;
                true
            }
            Source::Found => {
                if shelf_slots_used < SHELF_LIMIT {
                    shelf_slots_used += 1;
                    true
                } else {
                    false
                }
            }
        })
        .map(|rom| Shelved {
            path: rom.path,
            source: rom.source,
        })
        .collect()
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
    fn a_shelf_title_is_clean_and_its_path_is_the_file() {
        let profile = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(profile.path()));
        std::fs::create_dir_all(paths.roms_dir()).unwrap();
        let rom = paths.roms_dir().join("Captain_s Racin_ Quest (U) [!].z64");
        std::fs::write(&rom, b"rom").unwrap();
        remember(&paths, &rom).unwrap();

        let shelf = discover(&paths);
        assert_eq!(shelf.len(), 1);
        assert_eq!(shelf[0].title, "Captain's Racin' Quest");
        assert_eq!(shelf[0].path, rom);
        assert_eq!(build_candidates(&paths)[0].path, rom);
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

    #[test]
    fn every_played_or_added_game_can_be_built_however_long_the_shelf() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(dir.path()));
        let games = |folder: &str, count: usize| -> Vec<PathBuf> {
            let folder = dir.path().join(folder);
            std::fs::create_dir_all(&folder).unwrap();
            let files = (0..count).map(|n| folder.join(format!("{n:03}.z64")));
            files.inspect(|file| std::fs::write(file, "").unwrap()).collect()
        };
        let played = games("played", RECENT_LIMIT + 1);
        let added = games("added", SHELF_LIMIT + 1);
        let found = games("roms", 1);
        for rom in &played {
            remember(&paths, rom).unwrap();
        }
        add(&paths, &[dir.path().join("added")]).unwrap();

        let shelf = discover(&paths);
        assert_eq!(shelf.len(), SHELF_LIMIT);
        let shown = |source| shelf.iter().filter(|rom| rom.source == source).count();
        assert_eq!(shown(Source::Played), RECENT_LIMIT);
        let builds = build_candidates(&paths);
        let paths_of = |source| {
            let games = builds.iter().filter(move |game| game.source == source);
            games.map(|game| game.path.clone()).collect::<Vec<_>>()
        };
        let mut latest_first = played;
        latest_first.reverse();
        assert_eq!(paths_of(Source::Played), latest_first);
        assert_eq!(paths_of(Source::Added), added);
        assert_eq!(paths_of(Source::Found), [PathBuf::new(); 0], "{found:?}");
    }

    #[test]
    fn duplicate_titles_receive_minimal_unique_disambiguators() {
        let profile = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(profile.path()));
        let dir = tempfile::tempdir().unwrap();
        let [us_dir, eu_dir] = ["us", "eu"].map(|sub| dir.path().join(sub));
        std::fs::create_dir_all(&us_dir).unwrap();
        std::fs::create_dir_all(&eu_dir).unwrap();

        // Case 1: identical filename across folders -> disambiguated by parent folder + filename.
        let copy_a = us_dir.join("alpha.z64");
        let copy_b = eu_dir.join("alpha.z64");
        // Case 2: distinct filenames cleaning to the same title -> disambiguated by filename.
        let rev_a = dir.path().join("Beta Quest (U) [!].z64");
        let rev_b = dir.path().join("Beta Quest (E).z64");
        // Case 3: unique title -> no disambiguator.
        let unique = dir.path().join("Solo Track.z64");
        for file in [&copy_a, &copy_b, &rev_a, &rev_b, &unique] {
            std::fs::write(file, b"rom").unwrap();
        }
        add(&paths, &[dir.path().to_path_buf()]).unwrap();

        let shelf = discover(&paths);
        let by_path = |p: &Path| shelf.iter().find(|rom| rom.path == p).unwrap();
        assert_eq!(by_path(&copy_a).disambiguator.as_deref(), Some("us/alpha.z64"));
        assert_eq!(by_path(&copy_b).disambiguator.as_deref(), Some("eu/alpha.z64"));
        assert_eq!(
            by_path(&rev_a).disambiguator.as_deref(),
            Some("Beta Quest (U) [!].z64")
        );
        assert_eq!(
            by_path(&rev_b).disambiguator.as_deref(),
            Some("Beta Quest (E).z64")
        );
        assert_eq!(by_path(&unique).disambiguator, None);
        assert!(by_path(&copy_a).detail().contains("us/alpha.z64"));
    }

    #[test]
    fn disconnected_recent_and_added_paths_stay_visible_as_unavailable_and_skip_builds() {
        let profile = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(profile.path()));
        let drive = tempfile::tempdir().unwrap();
        let recent_rom = drive.path().join("missing_recent.z64");
        let added_rom = drive.path().join("missing_added.z64");
        let local_rom = paths.roms_dir().join("local_ok.z64");
        std::fs::create_dir_all(paths.roms_dir()).unwrap();
        std::fs::write(&recent_rom, b"rom").unwrap();
        std::fs::write(&added_rom, b"rom").unwrap();
        std::fs::write(&local_rom, b"rom").unwrap();

        remember(&paths, &recent_rom).unwrap();
        add(&paths, &[added_rom.clone(), drive.path().join("unmounted_folder")]).unwrap();

        // Simulate disconnecting the external drive by removing those files.
        std::fs::remove_file(&recent_rom).unwrap();
        std::fs::remove_file(&added_rom).unwrap();

        let shelf = discover(&paths);
        assert_eq!(shelf.len(), 3);
        assert_eq!(shelf[0].path, recent_rom);
        assert!(!shelf[0].available);
        assert!(shelf[0].is_recent());
        assert!(shelf[0].detail().contains("Path unavailable"));

        assert_eq!(shelf[1].path, added_rom);
        assert!(!shelf[1].available);
        assert!(!shelf[1].is_recent());
        assert!(shelf[1].detail().contains("Path unavailable"));

        assert_eq!(shelf[2].path, local_rom);
        assert!(shelf[2].available);

        // Build candidates must strictly exclude unreachable paths.
        let candidates = build_candidates(&paths);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].path, local_rom);
    }

    #[cfg(unix)]
    #[test]
    fn disconnected_history_does_not_starve_reachable_discovered_roms_past_shelf_limit() {
        use crate::aot_manager::tests::{until, Bench};
        use crate::before_play::{plan_launch, LaunchPlan};

        let profile = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(profile.path()));
        std::fs::create_dir_all(paths.roms_dir()).unwrap();

        // Populate 260 (> SHELF_LIMIT) disconnected recent history entries.
        let missing_history: Vec<PathBuf> = (0..SHELF_LIMIT + 4)
            .map(|i| profile.path().join(format!("unmounted/missing_{i:03}.z64")))
            .collect();
        save_list(&recent_file(&paths), &missing_history).unwrap();

        // Add one reachable discovered ROM in the profile's roms directory.
        let bench = Bench::new("exit 0");
        let found_rom = paths.roms_dir().join("reachable_found.z64");
        let mut image = vec![0x11u8; 0x2000];
        image[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        std::fs::write(&found_rom, image).unwrap();

        let candidates = build_candidates(&paths);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].path, found_rom);
        assert_eq!(candidates[0].source, Source::Found);

        // Scanning build_candidates gives the reachable discovered ROM a real
        // phase and non-Unknown LaunchPlan rather than starving it.
        let native = bench.without_a_game();
        native.set_automatic(false).unwrap();
        native.shelve(candidates);
        until("discovered ROM scanned", || native.phase(&found_rom).is_some());
        let plan = plan_launch(
            native.phase(&found_rom).as_ref(),
            native.crashed_early(&found_rom),
            native.automatic(),
            native.unavailable(),
            false,
            true,
        );
        assert_ne!(
            plan,
            LaunchPlan::Unknown,
            "reachable discovered ROM must not starve into LaunchPlan::Unknown"
        );
    }
}
