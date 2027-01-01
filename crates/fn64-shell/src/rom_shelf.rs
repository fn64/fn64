//! The home view's ROM shelf: recently booted ROMs, then files and folders the
//! player dropped on it, then ROMs found in the profile's `roms` folder, `~/ROMs` and its immediate subfolders. Nothing
//! deeper is searched.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use crate::aot_manager::Shelved;
use crate::aot_policy::Source;
use crate::game_identity::LocalCoverImage;
use crate::profile_paths::ProfilePaths;

/// How many games the shelf shows as recently played, and in all.
const RECENT_LIMIT: usize = 12;
const SHELF_LIMIT: usize = 256;
const INDEX_SCHEMA: &str = "fn64.library-index.v1";
/// Process-local serialization paired with `library-index.lock` so concurrent
/// UI preference toggles and background `LibraryIndexer` passes never clobber
/// each other's updates to `library-index.json`.
static INDEX_IO_MUTEX: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShelfRom {
    pub path: PathBuf,
    pub title: String,
    /// Clean filename/fallback title prior to catalog or custom overrides.
    pub raw_title: String,
    /// Optional user-configured custom title override from `fn64.toml`.
    pub custom_title: Option<String>,
    /// Optional resolved genre (custom override -> exact-SHA art manifest -> homebrew).
    pub genre: Option<String>,
    /// Optional user-configured custom genre override from `fn64.toml`.
    pub custom_genre: Option<String>,
    /// Optional release year from exact-SHA art manifest metadata.
    pub year: Option<u16>,
    /// Optional developer studio from exact-SHA art manifest metadata.
    pub developer: Option<String>,
    /// Optional player count label (e.g. `"1-4P"`) from exact-SHA art manifest metadata.
    pub players: Option<String>,
    /// Optional 1-line game summary from exact-SHA art manifest metadata.
    pub summary: Option<String>,
    pub source: Source,
    /// Minimal path context added when another shelf entry shares `title`.
    pub disambiguator: Option<String>,
    /// `false` when a remembered or explicitly added ROM path is currently
    /// unreachable (e.g. disconnected external drive or moved file).
    pub available: bool,
    /// Normalized `.z64` SHA-256 once asynchronously indexed (never blocks startup
    /// on full ROM discovery).
    pub canonical_sha256: Option<String>,
    /// Normalized `.z64` SHA-1 once asynchronously indexed, used as an exact
    /// cryptographic fallback for `art-manifest.json` entries that omit `sha256`.
    pub canonical_sha1: Option<String>,
    /// Alternate paths on disk that share `canonical_sha256` and were collapsed
    /// into this single canonical shelf entry.
    pub duplicate_paths: Vec<PathBuf>,
    /// Whether the player starred this game as a favorite in this profile.
    pub favorite: bool,
    /// Opt-in local custom cover image path, if configured or present under
    /// `<profile>/covers/<sha256>.png`. Never fetched over the network.
    pub custom_cover_path: Option<PathBuf>,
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

    /// Stable preference key for favorites and local covers: canonical
    /// normalized SHA-256 once indexed, falling back to `path:<abs>`.
    pub fn preference_key(&self) -> String {
        match &self.canonical_sha256 {
            Some(sha) => sha.clone(),
            None => path_pref_key(&self.path),
        }
    }

    pub fn detail(&self) -> Cow<'static, str> {
        let base = self.source_label();
        let dup = (!self.duplicate_paths.is_empty()).then(|| {
            let total = self.duplicate_paths.len() + 1;
            format!("{total} copies")
        });
        let mut parts: Vec<Cow<'_, str>> = vec![Cow::Borrowed(base)];
        if let Some(tag) = self.disambiguator.as_deref() {
            parts.push(Cow::Borrowed(tag));
        }
        if let Some(dup) = dup {
            parts.push(Cow::Owned(dup));
        }
        if !self.available {
            parts.push(Cow::Borrowed("Path unavailable"));
        }
        if parts.len() == 1 {
            Cow::Borrowed(base)
        } else {
            Cow::Owned(
                parts
                    .iter()
                    .map(Cow::as_ref)
                    .collect::<Vec<_>>()
                    .join(" / "),
            )
        }
    }
}

fn path_pref_key(path: &Path) -> String {
    format!("path:{}", path.display())
}

fn index_file(paths: &ProfilePaths) -> PathBuf {
    paths.saves_dir().with_file_name("library-index.json")
}

fn index_lock_file(paths: &ProfilePaths) -> PathBuf {
    paths.saves_dir().with_file_name("library-index.lock")
}

fn with_index_lock<T>(
    paths: &ProfilePaths,
    f: impl FnOnce() -> std::io::Result<T>,
) -> std::io::Result<T> {
    let _in_proc = INDEX_IO_MUTEX
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let lock_path = index_lock_file(paths);
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let lock_file = std::fs::File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)?;
    lock_file.lock()?;
    f()
}

fn short_sha(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

/// Fast shallow snapshot of remembered lists and immediate folder entries used
/// to skip redundant `Focused(true)` restarts when nothing on disk changed.
pub fn shallow_folder_signature(paths: &ProfilePaths) -> FolderSignature {
    let mut sig = load_list(&recent_file(paths));
    let added = load_list(&added_file(paths));
    sig.extend(added.iter().cloned());
    for folder in game_folders(paths) {
        sig.extend(roms_in(&folder));
    }
    for item in &added {
        if item.is_dir() {
            for sub in with_subfolders(item) {
                sig.extend(roms_in(&sub));
            }
        }
    }
    sig.into_iter()
        .map(|path| {
            let stamp = is_zip(&path).then(|| file_stamp(&path)).flatten();
            (path, stamp)
        })
        .collect()
}

pub type FolderSignature = Vec<(PathBuf, Option<FileStamp>)>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStamp {
    size_bytes: u64,
    modified_unix_secs: u64,
    #[serde(default)]
    modified_subsec_nanos: Option<u32>,
}

/// Opt-in local custom cover directory inside the profile (zero network I/O).
pub fn covers_dir(paths: &ProfilePaths) -> PathBuf {
    paths.roms_dir().with_file_name("covers")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexedFile {
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha1: Option<String>,
    #[serde(flatten)]
    stamp: FileStamp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HomebrewShelfMeta {
    pub title: String,
    pub genre: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryIndex {
    pub schema: String,
    #[serde(default)]
    pub entries: BTreeMap<PathBuf, IndexedFile>,
    #[serde(default)]
    pub favorites: BTreeSet<String>,
    #[serde(default)]
    pub custom_covers: BTreeMap<String, PathBuf>,
    #[serde(default)]
    pub homebrew_metadata: BTreeMap<String, HomebrewShelfMeta>,
}

impl Default for LibraryIndex {
    fn default() -> Self {
        Self {
            schema: INDEX_SCHEMA.to_owned(),
            entries: BTreeMap::new(),
            favorites: BTreeSet::new(),
            custom_covers: BTreeMap::new(),
            homebrew_metadata: BTreeMap::new(),
        }
    }
}

pub fn load_index(paths: &ProfilePaths) -> LibraryIndex {
    let file = index_file(paths);
    let Ok(text) = std::fs::read_to_string(&file) else {
        return LibraryIndex::default();
    };
    match serde_json::from_str::<LibraryIndex>(&text) {
        Ok(index) if index.schema == INDEX_SCHEMA => index,
        Ok(_) => LibraryIndex::default(),
        Err(error) => {
            eprintln!(
                "[fn64-shell] ignoring unreadable library index {}: {error}",
                file.display()
            );
            LibraryIndex::default()
        }
    }
}

pub fn save_index(paths: &ProfilePaths, index: &LibraryIndex) -> std::io::Result<()> {
    let file = index_file(paths);
    let text = serde_json::to_string_pretty(index).map_err(std::io::Error::other)?;
    crate::video_config::write_atomic(&file, &text)
}

/// Remove a previously added file or folder from the user's library list.
#[allow(dead_code)]
pub fn remove_added(paths: &ProfilePaths, target: &Path) -> std::io::Result<()> {
    let file = added_file(paths);
    let abs = std::path::absolute(target)?;
    let mut added = load_list(&file);
    added.retain(|entry| *entry != abs && *entry != target);
    save_list(&file, &added)
}

/// List user-chosen folders saved in `added-roms.json`, including currently
/// unmounted or missing folder entries so players can remove them cleanly.
pub fn user_added_folders(paths: &ProfilePaths) -> Vec<PathBuf> {
    load_list(&added_file(paths))
        .into_iter()
        .filter(|path| path.is_dir() || (!path.is_file() && !is_rom(path)))
        .collect()
}

/// Toggle favorite state for `rom` in this profile (persisted atomically under lock).
pub fn toggle_favorite(paths: &ProfilePaths, rom: &ShelfRom) -> std::io::Result<bool> {
    with_index_lock(paths, || {
        let mut index = load_index(paths);
        let key = rom.preference_key();
        let path_key = path_pref_key(&rom.path);
        let was_favorite = index.favorites.contains(&key) || index.favorites.contains(&path_key);
        index.favorites.remove(&key);
        index.favorites.remove(&path_key);
        if !was_favorite {
            index.favorites.insert(key);
        }
        save_index(paths, &index)?;
        Ok(!was_favorite)
    })
}

/// Bind an opt-in local PNG cover image to `rom` in this profile. Validates the
/// PNG locally first (off the UI thread when invoked from `rom_drop`) so
/// malformed files fail loudly instead of breaking covers.
pub fn set_custom_cover(
    paths: &ProfilePaths,
    rom: &ShelfRom,
    png_path: &Path,
) -> Result<LocalCoverImage, String> {
    let abs = std::path::absolute(png_path)
        .map_err(|error| format!("cannot resolve cover path {}: {error}", png_path.display()))?;
    let abs = if let Some(sha) = &rom.canonical_sha256 {
        crate::box_art::import_custom_cover(paths, sha, &abs).map_err(|e| e.to_string())?
    } else {
        abs
    };
    let decoded = crate::box_art::load_cover_image(&abs).map_err(|e| e.to_string())?;
    with_index_lock(paths, || {
        let mut index = load_index(paths);
        let key = rom.preference_key();
        let path_key = path_pref_key(&rom.path);
        index.custom_covers.remove(&path_key);
        index.custom_covers.insert(key, abs);
        save_index(paths, &index)
    })
    .map_err(|error| format!("cannot save custom cover preference: {error}"))?;
    Ok(decoded)
}

/// Clear a game's opt-in local custom cover so it reverts to procedural art.
pub fn clear_custom_cover(paths: &ProfilePaths, rom: &ShelfRom) -> std::io::Result<()> {
    with_index_lock(paths, || {
        let mut index = load_index(paths);
        let key = rom.preference_key();
        let path_key = path_pref_key(&rom.path);
        if let Some(sha) = &rom.canonical_sha256 {
            crate::box_art::clear_custom_cover(paths, sha).map_err(std::io::Error::other)?;
        }
        index.custom_covers.remove(&key);
        index.custom_covers.remove(&path_key);
        save_index(paths, &index)
    })
}

/// Compute canonical normalized `(sha256, sha1)` digests in a single streaming
/// pass for uncompressed aligned N64 ROMs, falling back to `fn64_rom_intake`
/// for ZIP/gzip archives and edge-case/invalid inputs.
fn fingerprint_rom_digests(
    path: &Path,
    cancel: &AtomicBool,
) -> Result<Option<(String, Option<String>)>, fn64_rom_intake::RomIntakeError> {
    if cancel.load(Ordering::Acquire) {
        return Ok(None);
    }
    if !is_zip(path) {
        if let Some(digests) = stream_raw_rom_digests(path, cancel)? {
            return Ok(Some((digests.0, Some(digests.1))));
        }
        if cancel.load(Ordering::Acquire) {
            return Ok(None);
        }
    }
    let Some(fp) = fn64_rom_intake::fingerprint_rom_file(path, || cancel.load(Ordering::Acquire))?
    else {
        return Ok(None);
    };
    if cancel.load(Ordering::Acquire) {
        return Ok(None);
    }
    let sha1 = fn64_rom_intake::ingest_rom_file(path)
        .ok()
        .map(|rom| crate::box_art::catalog_sha1(&rom.bytes));
    Ok(Some((fp.sha256, sha1)))
}

fn stream_raw_rom_digests(
    path: &Path,
    cancel: &AtomicBool,
) -> Result<Option<(String, String)>, fn64_rom_intake::RomIntakeError> {
    use sha2::{Digest as _, Sha256};
    use std::io::Read as _;

    const CHUNK: usize = 64 * 1024;
    const MAX_ROM_BYTES: u64 = 64 * 1024 * 1024;

    let mut options = std::fs::File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let Ok(mut file) = options.open(path) else {
        return Ok(None);
    };
    let Ok(meta) = file.metadata() else {
        return Ok(None);
    };
    let len = meta.len();
    if !meta.is_file() || len < 0x40 || len > MAX_ROM_BYTES || !len.is_multiple_of(4) {
        return Ok(None);
    }
    let mut magic = [0u8; 4];
    if file.read_exact(&mut magic).is_err() {
        return Ok(None);
    }
    let order = match magic {
        [0x80, 0x37, 0x12, 0x40] => 0u8, // .z64 big-endian
        [0x37, 0x80, 0x40, 0x12] => 1u8, // .v64 byte-swapped
        [0x40, 0x12, 0x37, 0x80] => 2u8, // .n64 little-endian
        _ => return Ok(None),
    };
    let normalize = |words: &mut [u8]| match order {
        1 => {
            for pair in words.chunks_exact_mut(2) {
                pair.swap(0, 1);
            }
        }
        2 => {
            for word in words.chunks_exact_mut(4) {
                word.reverse();
            }
        }
        _ => {}
    };

    let mut sha256 = Sha256::new();
    let mut sha1 = crate::box_art::CatalogSha1::new();
    let mut pending = Vec::with_capacity(CHUNK + 4);
    pending.extend_from_slice(&magic);
    let mut buf = vec![0u8; CHUNK];
    let mut total = 4u64;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Ok(None);
        }
        let aligned = pending.len() & !3;
        if aligned > 0 {
            normalize(&mut pending[..aligned]);
            sha256.update(&pending[..aligned]);
            sha1.update(&pending[..aligned]);
            pending.drain(..aligned);
        }
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => return Ok(None),
        };
        total += n as u64;
        if total > MAX_ROM_BYTES {
            return Ok(None);
        }
        pending.extend_from_slice(&buf[..n]);
    }
    if !pending.is_empty() || total != len {
        return Ok(None);
    }
    Ok(Some((format!("{:x}", sha256.finalize()), sha1.finish())))
}

pub fn normalized_rom_sha256_cancellable(
    path: &Path,
    cancel: &AtomicBool,
) -> Result<Option<String>, String> {
    fn64_rom_intake::fingerprint_rom_file(path, || cancel.load(Ordering::Relaxed))
        .map(|result| result.map(|fp| fp.sha256))
        .map_err(|error| format!("{}: {error}", path.display()))
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    Some(FileStamp {
        size_bytes: meta.len(),
        modified_unix_secs: mtime.as_secs(),
        modified_subsec_nanos: Some(mtime.subsec_nanos()),
    })
}

pub fn is_zip(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
}

fn migrate_path_in_list(file: &Path, old_path: &Path, new_path: &Path) -> std::io::Result<bool> {
    let mut list = load_list(file);
    let mut changed = false;
    let mut deduped = Vec::with_capacity(list.len());
    for item in list.drain(..) {
        let mapped = if item == old_path {
            changed = true;
            new_path.to_path_buf()
        } else {
            item
        };
        if !deduped.contains(&mapped) {
            deduped.push(mapped);
        }
    }
    if changed {
        save_list(file, &deduped)?;
    }
    Ok(changed)
}

/// Explicitly repair/relink a missing shelf entry `missing_path` to its moved
/// `replacement_path`. When `missing_path` has a previously indexed SHA-256,
/// refuses loudly if `replacement_path` does not match the exact normalized
/// ROM identity.
pub fn relink_missing_rom(
    paths: &ProfilePaths,
    missing_path: &Path,
    replacement_path: &Path,
) -> Result<String, String> {
    let abs_new = std::path::absolute(replacement_path).map_err(|error| {
        format!(
            "cannot resolve replacement path {}: {error}",
            replacement_path.display()
        )
    })?;
    if !abs_new.is_file() {
        return Err(format!(
            "replacement file {} does not exist",
            abs_new.display()
        ));
    }
    let cancel = AtomicBool::new(false);
    let stamp = file_stamp(&abs_new).ok_or("Cannot inspect replacement ROM")?;
    let new_sha = normalized_rom_sha256_cancellable(&abs_new, &cancel)?
        .ok_or_else(|| "relink cancelled".to_owned())?;
    with_index_lock(paths, || {
        if file_stamp(&abs_new) != Some(stamp) {
            return Err(std::io::Error::other("Replacement ROM changed during validation"));
        }
        let mut index = load_index(paths);
        if let Some(previous) = index.entries.get(missing_path) {
            if previous.sha256 != new_sha {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "selected file does not match the moved ROM identity (expected {}, found {})",
                        short_sha(&previous.sha256),
                        short_sha(&new_sha),
                    ),
                ));
            }
        }
        let _ = migrate_path_in_list(&recent_file(paths), missing_path, &abs_new)?;
        let _ = migrate_path_in_list(&added_file(paths), missing_path, &abs_new)?;

        let old_key = path_pref_key(missing_path);
        if index.favorites.remove(&old_key) {
            index.favorites.insert(new_sha.clone());
        }
        if let Some(cover) = index.custom_covers.remove(&old_key) {
            index.custom_covers.entry(new_sha.clone()).or_insert(cover);
        }
        index.entries.remove(missing_path);
        index.entries.insert(
            abs_new,
            IndexedFile {
                sha256: new_sha.clone(),
                sha1: None,
                stamp,
            },
        );
        save_index(paths, &index)
    })
    .map_err(|error| error.to_string())?;
    Ok(new_sha)
}

/// Snapshot produced asynchronously by [`LibraryIndexer`].
#[derive(Debug, Clone)]
pub struct LibraryIndexSnapshot {
    pub generation: u64,
    pub indexing: bool,
    pub shelf: Vec<ShelfRom>,
    /// Decoded opt-in local covers keyed by `ShelfRom::preference_key()`.
    pub covers: HashMap<String, LocalCoverImage>,
    /// Count of previously missing entries automatically relinked on this pass.
    pub auto_relinked: usize,
    pub rejected_archives: usize,
    pub archive_examples: Vec<String>,
}

/// Asynchronous background library indexer with cooperative cancellation.
///
/// Startup never performs recursive `~` scans or eager full discovery: each
/// `refresh` spawns a cancellable worker over the profile's shallow folder set,
/// hashes ROMs in 64 KiB chunks, groups canonical duplicates by normalized
/// SHA-256, automatically relinks moved files whose SHA-256 matches a missing
/// entry, and decodes opt-in local PNG covers off the UI thread.
pub struct LibraryIndexer {
    paths: ProfilePaths,
    generation: AtomicU64,
    active_cancel: Mutex<Option<Arc<AtomicBool>>>,
    latest: Arc<Mutex<LibraryIndexSnapshot>>,
}

impl LibraryIndexer {
    pub fn new(paths: ProfilePaths) -> Self {
        let initial_shelf = discover(&paths);
        Self {
            paths,
            generation: AtomicU64::new(0),
            active_cancel: Mutex::new(None),
            latest: Arc::new(Mutex::new(LibraryIndexSnapshot {
                generation: 0,
                indexing: false,
                shelf: initial_shelf,
                covers: HashMap::new(),
                auto_relinked: 0,
                rejected_archives: 0,
                archive_examples: Vec::new(),
            })),
        }
    }

    /// Cooperatively cancel any active scan (e.g. when folders change or the
    /// home window closes).
    pub fn cancel(&self) {
        if let Some(flag) = self
            .active_cancel
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            flag.store(true, Ordering::Relaxed);
        }
    }

    pub fn snapshot(&self) -> LibraryIndexSnapshot {
        self.latest
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Start a new background index pass, cancelling any prior pass first.
    /// Calls `notify` once complete (or immediately if cancelled before start).
    pub fn refresh<F>(&self, notify: F) -> u64
    where
        F: Fn() + Send + 'static,
    {
        self.refresh_with_hook(notify, || {})
    }

    /// Testable variant invoking `per_file_hook` before each file hash so
    /// deterministic cancellation tests can block mid-scan without sleeping.
    pub(crate) fn refresh_with_hook<F, H>(&self, notify: F, per_file_hook: H) -> u64
    where
        F: Fn() + Send + 'static,
        H: Fn() + Send + 'static,
    {
        self.cancel();
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let cancel = Arc::new(AtomicBool::new(false));
        *self
            .active_cancel
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&cancel));
        {
            let mut latest = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
            latest.generation = generation;
            latest.indexing = true;
        }
        let paths = self.paths.clone();
        let latest = Arc::clone(&self.latest);
        let spawned = std::thread::Builder::new()
            .name("fn64-library-index".into())
            .spawn(move || {
                let result = run_index_pass(&paths, generation, &cancel, per_file_hook);
                if let Some(snapshot) = result {
                    let mut guard = latest.lock().unwrap_or_else(PoisonError::into_inner);
                    // A newer refresh may start after the last hash but before publication.
                    if snapshot.generation == guard.generation && !cancel.load(Ordering::Acquire) {
                        *guard = snapshot;
                        drop(guard);
                        notify();
                    }
                } else {
                    let mut guard = latest.lock().unwrap_or_else(PoisonError::into_inner);
                    if guard.generation == generation {
                        guard.indexing = false;
                    }
                }
            });
        if spawned.is_err() {
            let mut guard = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
            guard.indexing = false;
        }
        generation
    }
}

impl Drop for LibraryIndexer {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn run_index_pass(
    paths: &ProfilePaths,
    generation: u64,
    cancel: &AtomicBool,
    per_file_hook: impl Fn(),
) -> Option<LibraryIndexSnapshot> {
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let index = load_index(paths);

    let recent = load_list(&recent_file(paths));
    let added = load_list(&added_file(paths));
    let folders = game_folders(paths);

    // Collect all currently reachable candidate files (shallow: at most one subfolder level).
    let mut reachable_files: Vec<PathBuf> = Vec::new();
    let mut seen_reachable: HashSet<PathBuf> = HashSet::new();
    for path in &recent {
        if path.is_file() && seen_reachable.insert(path.clone()) {
            reachable_files.push(path.clone());
        }
    }
    for item in &added {
        for rom in added_entries(item) {
            if rom.available && seen_reachable.insert(rom.path.clone()) {
                reachable_files.push(rom.path);
            }
        }
    }
    for folder in &folders {
        for rom in roms_in(folder) {
            if seen_reachable.insert(rom.clone()) {
                reachable_files.push(rom);
            }
        }
    }

    let mut results = Vec::new();
    for path in reachable_files {
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        per_file_hook();
        let Some(stamp) = file_stamp(&path) else {
            continue;
        };
        let identity = match index
            .entries
            .get(&path)
            .filter(|e| e.stamp == stamp && e.sha1.is_some())
        {
            Some(entry) => Ok((entry.sha256.clone(), entry.sha1.clone())),
            None => match fingerprint_rom_digests(&path, cancel) {
                Ok(Some(digests)) => Ok(digests),
                Ok(None) => return None,
                Err(error) => Err(error),
            },
        };
        results.push((path, stamp, identity));
    }

    let mut rejected_archives = 0;
    let mut archive_examples = Vec::new();
    let mut auto_relinked = 0;
    // Recheck stamps after acquiring the lock. A file can change while another
    // preference write holds the lock or while a later ROM is still hashing.
    let merged_index = match with_index_lock(paths, || {
        let mut latest = load_index(paths);
        let mut changed = false;
        let mut reachable = HashMap::new();
        let mut promotions = Vec::new();
        for (path, stamp, identity) in results {
            if cancel.load(Ordering::Acquire) {
                return Ok(None);
            }
            if file_stamp(&path) != Some(stamp) {
                continue;
            }
            let (sha, sha1) = match identity {
                Ok(digests) => digests,
                Err(error) => {
                    changed |= latest.entries.remove(&path).is_some();
                    if is_zip(&path)
                        && !matches!(error, fn64_rom_intake::RomIntakeError::ArchiveEmpty)
                    {
                        rejected_archives += 1;
                        if archive_examples.len() < 3 {
                            let name: String = path
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .chars()
                                .take(60)
                                .collect();
                            archive_examples
                                .push(format!("{name}: {error}").chars().take(160).collect());
                        }
                    }
                    continue;
                }
            };
            let record = IndexedFile {
                sha256: sha.clone(),
                sha1,
                stamp,
            };
            if latest.entries.get(&path) != Some(&record) {
                latest.entries.insert(path.clone(), record);
                changed = true;
            }
            promotions.push((path_pref_key(&path), sha.clone()));
            reachable.entry(sha).or_insert(path);
        }
        for missing in recent.iter().chain(added.iter().filter(|p| is_rom(p))) {
            if cancel.load(Ordering::Acquire) {
                return Ok(None);
            }
            if missing.is_file() {
                continue;
            }
            let Some(record) = latest.entries.get(missing) else {
                continue;
            };
            let Some(found) = reachable.get(&record.sha256) else {
                continue;
            };
            if file_stamp(found) != latest.entries.get(found).map(|e| e.stamp) {
                continue;
            }
            let played = migrate_path_in_list(&recent_file(paths), missing, found)?;
            let added = migrate_path_in_list(&added_file(paths), missing, found)?;
            if played || added {
                promotions.push((path_pref_key(missing), record.sha256.clone()));
                latest.entries.remove(missing);
                changed = true;
                auto_relinked += 1;
            }
        }
        for (old_key, sha) in promotions {
            if latest.favorites.remove(&old_key) {
                latest.favorites.insert(sha.clone());
                changed = true;
            }
            if let Some(cover) = latest.custom_covers.remove(&old_key) {
                latest.custom_covers.entry(sha).or_insert(cover);
                changed = true;
            }
        }
        if cancel.load(Ordering::Acquire) {
            return Ok(None);
        }
        if changed {
            save_index(paths, &latest)?;
        }
        Ok(Some(latest))
    }) {
        Ok(result) => result?,
        Err(error) => {
            eprintln!("[fn64-shell] cannot save library index: {error}");
            load_index(paths)
        }
    };

    let shelf = discover_with_index(paths, &merged_index);
    let mut covers = HashMap::new();
    let household = paths.household();
    let household_index = (household != *paths).then(|| load_index(&household));
    let hb_covers_dir = crate::homebrew::homebrew_covers_cache_dir(paths);
    for rom in &shelf {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        if let Some(cover_path) = &rom.custom_cover_path {
            if let Ok(image) = crate::box_art::load_cover_image(cover_path) {
                covers.insert(rom.preference_key(), image);
                continue;
            }
        }
        if let Some(sha) = rom.canonical_sha256.as_deref() {
            let sha_lower = sha.to_ascii_lowercase();
            if let Some(cover_sha) =
                lookup_homebrew_meta(&merged_index, household_index.as_ref(), &sha_lower)
                    .and_then(|meta| meta.cover_sha256.as_deref())
            {
                if let Some(image) = crate::homebrew::load_cached_cover(&hb_covers_dir, cover_sha) {
                    covers.insert(rom.preference_key(), image);
                }
            }
        }
    }

    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    Some(LibraryIndexSnapshot {
        generation,
        indexing: false,
        shelf,
        covers,
        auto_relinked,
        rejected_archives,
        archive_examples,
    })
}

fn recent_file(paths: &ProfilePaths) -> PathBuf {
    paths.saves_dir().with_file_name("recent-roms.json")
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

/// Record a newly installed and already-verified ROM (`.z64` or `.zip`) in
/// `library-index.json` so it appears on the shelf immediately without waiting
/// for a second full hash pass.
#[cfg(test)]
pub fn record_indexed_rom(
    paths: &ProfilePaths,
    rom_path: &Path,
    canonical_sha256: &str,
) -> std::io::Result<()> {
    record_indexed_rom_with_homebrew_meta(paths, rom_path, canonical_sha256, None)
}

/// Record a newly installed verified homebrew ROM along with its curated title
/// and genre so the library shows both immediately offline.
#[cfg_attr(not(test), allow(dead_code))]
pub fn record_indexed_homebrew(
    paths: &ProfilePaths,
    rom_path: &Path,
    canonical_sha256: &str,
    title: &str,
    genre: &str,
) -> std::io::Result<()> {
    record_indexed_homebrew_with_cover(paths, rom_path, canonical_sha256, title, genre, None)
}

/// Record a newly installed verified homebrew ROM along with its curated title,
/// genre, and optional verified cover SHA-256 so the Home shelf renders its
/// cached cover immediately offline.
pub fn record_indexed_homebrew_with_cover(
    paths: &ProfilePaths,
    rom_path: &Path,
    canonical_sha256: &str,
    title: &str,
    genre: &str,
    cover_sha256: Option<&str>,
) -> std::io::Result<()> {
    let cover_sha256 = cover_sha256
        .map(str::trim)
        .filter(|sha| fn64_boot_harness::is_valid_sha256_hex(sha))
        .map(str::to_ascii_lowercase);
    let meta = HomebrewShelfMeta {
        title: title.trim().to_owned(),
        genre: genre.trim().to_owned(),
        cover_sha256,
    };
    record_indexed_rom_with_homebrew_meta(paths, rom_path, canonical_sha256, Some(meta))
}

/// Backfill or update the verified `cover_sha256` on an already-installed
/// homebrew ROM's shelf metadata so previously installed Free Games also pick
/// up their cached cover on the Home shelf across restarts.
pub fn record_homebrew_cover_sha(
    paths: &ProfilePaths,
    rom_sha256: &str,
    title: &str,
    genre: &str,
    cover_sha256: &str,
) -> std::io::Result<()> {
    let rom_sha = rom_sha256.to_ascii_lowercase();
    let cover_sha = cover_sha256.to_ascii_lowercase();
    if !fn64_boot_harness::is_valid_sha256_hex(&rom_sha)
        || !fn64_boot_harness::is_valid_sha256_hex(&cover_sha)
    {
        return Ok(());
    }
    let update = |target: &ProfilePaths| -> std::io::Result<()> {
        with_index_lock(target, || {
            let mut index = load_index(target);
            let entry = index
                .homebrew_metadata
                .entry(rom_sha.clone())
                .or_insert_with(|| HomebrewShelfMeta {
                    title: title.trim().to_owned(),
                    genre: genre.trim().to_owned(),
                    cover_sha256: None,
                });
            if entry.cover_sha256.as_deref() == Some(cover_sha.as_str()) {
                return Ok(());
            }
            entry.cover_sha256 = Some(cover_sha.clone());
            save_index(target, &index)
        })
    };
    update(paths)?;
    let household = paths.household();
    if household != *paths {
        update(&household)?;
    }
    Ok(())
}

fn record_indexed_rom_with_homebrew_meta(
    paths: &ProfilePaths,
    rom_path: &Path,
    canonical_sha256: &str,
    homebrew_meta: Option<HomebrewShelfMeta>,
) -> std::io::Result<()> {
    let abs = std::path::absolute(rom_path)?;
    let Some(stamp) = file_stamp(&abs) else {
        return Ok(());
    };
    let sha_lower = canonical_sha256.to_ascii_lowercase();
    with_index_lock(paths, || {
        let mut index = load_index(paths);
        index.entries.insert(
            abs,
            IndexedFile {
                sha256: canonical_sha256.to_owned(),
                sha1: None,
                stamp,
            },
        );
        if let Some(meta) = homebrew_meta.clone() {
            index.homebrew_metadata.insert(sha_lower.clone(), meta);
        }
        save_index(paths, &index)
    })?;
    if let Some(meta) = homebrew_meta {
        let household = paths.household();
        if household != *paths {
            with_index_lock(&household, || {
                let mut index = load_index(&household);
                index.homebrew_metadata.insert(sha_lower.clone(), meta);
                save_index(&household, &index)
            })?;
        }
    }
    Ok(())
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
    if !paths.library_isolated() {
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
        raw_title: title.clone(),
        title,
        custom_title: None,
        genre: None,
        custom_genre: None,
        year: None,
        developer: None,
        players: None,
        summary: None,
        source,
        disambiguator: None,
        available,
        canonical_sha256: None,
        canonical_sha1: None,
        duplicate_paths: Vec::new(),
        favorite: false,
        custom_cover_path: None,
    }
}

fn non_empty_trimmed(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn lookup_homebrew_meta<'a>(
    index: &'a LibraryIndex,
    household_index: Option<&'a LibraryIndex>,
    sha_lower: &str,
) -> Option<&'a HomebrewShelfMeta> {
    index
        .homebrew_metadata
        .get(sha_lower)
        .or_else(|| household_index.and_then(|h| h.homebrew_metadata.get(sha_lower)))
}

fn resolve_catalog_title(
    art_title: Option<&str>,
    hb_meta: Option<&HomebrewShelfMeta>,
) -> Option<String> {
    art_title
        .and_then(non_empty_trimmed)
        .map(|title| crate::display_title::uninvert_leading_article(&title))
        .filter(|title| !title.is_empty())
        .or_else(|| hb_meta.and_then(|m| non_empty_trimmed(&m.title)))
}

fn cached_sha1_for_sha256(
    index: &LibraryIndex,
    household_index: Option<&LibraryIndex>,
    sha_lower: &str,
) -> Option<String> {
    let find = |idx: &LibraryIndex| {
        idx.entries.values().find_map(|entry| {
            (entry.sha256.eq_ignore_ascii_case(sha_lower))
                .then(|| entry.sha1.clone())
                .flatten()
        })
    };
    find(index).or_else(|| household_index.and_then(find))
}

/// Resolve the curated player-facing title for one canonical normalized ROM
/// using exact cryptographic-digest matching (`sha256`, then `sha1` fallback):
/// 1. Per-game `[game.<sha256>] title` override in `fn64.toml`
/// 2. Exact-digest entry in profile-cached `art-manifest.json`
/// 3. Exact-SHA256 installed homebrew metadata in `library-index.json`
///    (falling back to the shared household index for secondary player profiles)
///
/// Returns `None` when no curated metadata matches so callers fall back to the
/// ROM header (game launch) or clean filename (shelf). Performs zero network
/// I/O and never reads host filenames.
pub fn curated_title_for_rom(
    paths: &ProfilePaths,
    rom_sha256: &str,
    rom_sha1: Option<&str>,
) -> Option<String> {
    let sha_lower = rom_sha256.to_ascii_lowercase();
    if !fn64_boot_harness::is_valid_sha256_hex(&sha_lower) {
        return None;
    }
    if let Some(title) =
        crate::video_config::load_game_library_metadata(paths.config_dir(), &sha_lower).title
    {
        return Some(title);
    }
    let index = load_index(paths);
    let household = paths.household();
    let household_index = (household != *paths).then(|| load_index(&household));
    let resolved_sha1 = rom_sha1
        .map(str::to_owned)
        .or_else(|| cached_sha1_for_sha256(&index, household_index.as_ref(), &sha_lower));
    if let Some(title) = crate::box_art::load_cached_manifest(paths).and_then(|manifest| {
        manifest
            .lookup_exact_digest(&sha_lower, resolved_sha1.as_deref())
            .and_then(|entry| resolve_catalog_title(Some(&entry.title), None))
    }) {
        return Some(title);
    }
    let hb_meta = lookup_homebrew_meta(&index, household_index.as_ref(), &sha_lower);
    resolve_catalog_title(None, hb_meta)
}

/// Convenience wrapper for callers that only hold the normalized SHA-256
/// digest; consults any cached SHA-1 in `library-index.json` automatically.
pub fn curated_title_for_sha(paths: &ProfilePaths, rom_sha256: &str) -> Option<String> {
    curated_title_for_rom(paths, rom_sha256, None)
}

/// Apply clean display titles and genre metadata to shelf entries using
/// exact cryptographic-digest matching (`sha256`, then `sha1` fallback):
/// 1. Per-game overrides under `[game.<sha256>]` in `fn64.toml`
/// 2. Exact-digest entry in profile-cached `art-manifest.json`
/// 3. Exact-SHA256 installed homebrew metadata in `library-index.json`
/// 4. Clean tag-stripped filename fallback (`raw_title`)
pub fn apply_library_metadata(
    paths: &ProfilePaths,
    shelf: &mut [ShelfRom],
    index: &LibraryIndex,
) {
    let manifest = crate::box_art::load_cached_manifest(paths);
    let overrides = crate::video_config::load_all_game_library_metadata(paths.config_dir());
    let household = paths.household();
    let household_index = (household != *paths).then(|| load_index(&household));
    for rom in shelf.iter_mut() {
        let Some(sha) = rom.canonical_sha256.as_deref() else {
            rom.title = rom.raw_title.clone();
            rom.custom_title = None;
            rom.genre = None;
            rom.custom_genre = None;
            rom.year = None;
            rom.developer = None;
            rom.players = None;
            rom.summary = None;
            continue;
        };
        let sha_lower = sha.to_ascii_lowercase();
        let art_entry = manifest
            .as_ref()
            .and_then(|m| m.lookup_exact_digest(sha, rom.canonical_sha1.as_deref()));
        let hb_meta = lookup_homebrew_meta(index, household_index.as_ref(), &sha_lower);
        let user_override = overrides.get(&sha_lower);

        let custom_title = user_override.and_then(|o| o.title.clone());
        let catalog_title =
            resolve_catalog_title(art_entry.map(|e| e.title.as_str()), hb_meta);

        rom.custom_title = custom_title.clone();
        rom.title = custom_title
            .or(catalog_title)
            .unwrap_or_else(|| rom.raw_title.clone());

        let custom_genre = user_override.and_then(|o| o.genre.clone());
        let catalog_genre = art_entry
            .and_then(|e| e.genre.as_deref())
            .and_then(non_empty_trimmed)
            .or_else(|| hb_meta.and_then(|m| non_empty_trimmed(&m.genre)));

        rom.custom_genre = custom_genre.clone();
        rom.genre = custom_genre.or(catalog_genre);
        rom.year = art_entry.and_then(|e| e.year).filter(|&y| y > 0);
        rom.developer = art_entry
            .and_then(|e| e.developer.as_deref())
            .and_then(non_empty_trimmed);
        rom.players = art_entry
            .and_then(|e| e.players.as_deref())
            .and_then(non_empty_trimmed);
        rom.summary = art_entry
            .and_then(|e| e.summary.as_deref())
            .and_then(non_empty_trimmed);
    }
}

/// Apply persisted index metadata (canonical SHA-256, duplicate collapsing,
/// favorites, and opt-in local cover paths) without blocking on disk hashing.
fn apply_index(shelf: Vec<ShelfRom>, index: &LibraryIndex, covers_root: &Path) -> Vec<ShelfRom> {
    let mut grouped: Vec<ShelfRom> = Vec::with_capacity(shelf.len());
    let mut by_sha: HashMap<String, usize> = HashMap::new();

    for mut rom in shelf {
        let indexed = index
            .entries
            .get(&rom.path)
            .filter(|e| !rom.available || file_stamp(&rom.path) == Some(e.stamp));
        let sha = indexed.map(|e| e.sha256.clone());
        let sha1 = indexed.and_then(|e| e.sha1.clone());
        if is_zip(&rom.path) && sha.is_none() {
            continue;
        }
        let pkey = path_pref_key(&rom.path);
        let fav = sha
            .as_ref()
            .is_some_and(|s| index.favorites.contains(s))
            || index.favorites.contains(&pkey);
        let cover_path = sha
            .as_ref()
            .and_then(|s| index.custom_covers.get(s).cloned())
            .or_else(|| index.custom_covers.get(&pkey).cloned())
            .or_else(|| {
                sha.as_ref()
                    .map(|s| covers_root.join(format!("{s}.png")))
                    .filter(|p| p.is_file())
            });
        rom.canonical_sha256 = sha.clone();
        rom.canonical_sha1 = sha1;
        rom.favorite = fav;
        rom.custom_cover_path = cover_path;

        if let Some(sha_key) = sha {
            if let Some(&existing_idx) = by_sha.get(&sha_key) {
                let existing = &mut grouped[existing_idx];
                // Prefer a reachable copy as primary if the earlier copy was unavailable.
                if !existing.available && rom.available {
                    let old_path = std::mem::replace(&mut existing.path, rom.path);
                    existing.available = true;
                    existing.raw_title = rom.raw_title;
                    existing.title = rom.title;
                    if !existing.duplicate_paths.contains(&old_path) {
                        existing.duplicate_paths.push(old_path);
                    }
                } else if !existing.duplicate_paths.contains(&rom.path) {
                    existing.duplicate_paths.push(rom.path);
                }
                if existing.canonical_sha1.is_none() {
                    existing.canonical_sha1 = rom.canonical_sha1;
                }
                existing.favorite |= rom.favorite;
                if existing.custom_cover_path.is_none() {
                    existing.custom_cover_path = rom.custom_cover_path;
                }
                continue;
            }
            by_sha.insert(sha_key, grouped.len());
        }
        grouped.push(rom);
    }
    grouped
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

fn library_with_index(
    paths: &ProfilePaths,
    played: usize,
    index: &LibraryIndex,
) -> Vec<ShelfRom> {
    let mut recent = load_list(&recent_file(paths));
    recent.retain(|path| {
        !is_zip(path)
            || index
                .entries
                .get(path)
                .is_some_and(|entry| !path.is_file() || file_stamp(path) == Some(entry.stamp))
    });
    recent.truncate(played);
    let raw = collect(recent, load_list(&added_file(paths)), &game_folders(paths));
    let mut grouped = apply_index(raw, index, &covers_dir(paths));
    apply_library_metadata(paths, &mut grouped, index);
    for rom in &mut grouped {
        rom.disambiguator = None;
    }
    disambiguate(&mut grouped);
    grouped
}

pub fn discover_with_index(paths: &ProfilePaths, index: &LibraryIndex) -> Vec<ShelfRom> {
    let mut shelf = library_with_index(paths, RECENT_LIMIT, index);
    shelf.truncate(SHELF_LIMIT);
    // Re-run disambiguation after truncation so a truncated entry never leaves
    // a surviving unique title with an unnecessary disambiguator.
    for rom in &mut shelf {
        rom.disambiguator = None;
    }
    disambiguate(&mut shelf);
    shelf
}

pub fn discover(paths: &ProfilePaths) -> Vec<ShelfRom> {
    let index = load_index(paths);
    discover_with_index(paths, &index)
}

/// The games to consider for native builds: every reachable played or added
/// game, however many the shelf shows, and the reachable found ones it has
/// room for. Disconnected paths and unshown played history past `RECENT_LIMIT`
/// never consume the `SHELF_LIMIT` budget for reachable discovered games.
pub fn build_candidates(paths: &ProfilePaths) -> Vec<Shelved> {
    let index = load_index(paths);
    let mut played_counted = 0usize;
    let mut shelf_slots_used = 0usize;
    library_with_index(paths, usize::MAX, &index)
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
    fn players_share_the_library_and_art_but_keep_personal_history() {
        let dir = tempfile::tempdir().unwrap();
        let first = ProfilePaths::resolve(Some(dir.path()));
        let other = first.player(&dir.path().join("other"));
        std::fs::create_dir_all(first.roms_dir()).unwrap();
        let game = first.roms_dir().join("sample.z64");
        std::fs::write(&game, b"rom").unwrap();
        remember(&first, &game).unwrap();
        assert_eq!(discover(&other)[0].path, game);
        assert_eq!(added_file(&first), added_file(&other));
        assert_eq!(covers_dir(&first), covers_dir(&other));
        assert_ne!(index_file(&first), index_file(&other));
        assert!(!recent_file(&other).exists());
    }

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
            native.unavailable().as_deref(),
            false,
            true,
        );
        assert_ne!(
            plan,
            LaunchPlan::Unknown,
            "reachable discovered ROM must not starve into LaunchPlan::Unknown"
        );
    }

    fn write_synthetic_rom(path: &Path, byte_order: &str, seed: u8) {
        let mut bytes = vec![seed; 0x2000];
        bytes[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        bytes[0x20..0x28].copy_from_slice(b"TEST ROM");
        match byte_order {
            "z64" => {}
            "v64" => bytes.chunks_exact_mut(2).for_each(|p| p.swap(0, 1)),
            "n64" => bytes.chunks_exact_mut(4).for_each(<[u8]>::reverse),
            other => panic!("unexpected byte order {other}"),
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn zip_shelf_verifies_before_grouping_builds_and_relink() {
        let temp = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(temp.path()));
        let folder = temp.path().join("games");
        let raw = folder.join("sample.z64");
        write_synthetic_rom(&raw, "z64", 5);
        let data = std::fs::read(&raw).unwrap();
        let expected = fn64_rom_intake::ingest_rom_file(&raw).unwrap().sha256;
        std::fs::remove_file(&raw).unwrap();
        add(&paths, std::slice::from_ref(&folder)).unwrap();
        let zip = folder.join("Sample.z64.ZIP");
        let scan = || run_index_pass(&paths, 1, &AtomicBool::new(false), || {}).unwrap();
        for (name, width) in [("inner.z64", 1), ("inner.n64", 4), ("inner.v64", 2)] {
            let mut swapped = data.clone();
            swapped.chunks_exact_mut(width).for_each(<[u8]>::reverse);
            for method in [0, 8] {
                let archive = crate::zip_fixture::build_zip(&[
                    (name, &swapped, method),
                    ("notes", b"hello", 0),
                ]);
                std::fs::write(&zip, &archive).unwrap();
                let shelf = scan().shelf;
                assert_eq!(shelf.len(), 1);
                assert_eq!(shelf[0].title, "Sample");
                assert_eq!(shelf[0].path, zip);
                assert_eq!(shelf[0].canonical_sha256.as_ref(), Some(&expected));
                assert_eq!(build_candidates(&paths)[0].path, zip);
            }
        }
        let mut index = load_index(&paths);
        index
            .entries
            .get_mut(&zip)
            .unwrap()
            .stamp
            .modified_subsec_nanos = None;
        save_index(&paths, &index).unwrap();
        assert!(discover(&paths).is_empty());
        assert!(build_candidates(&paths).is_empty());
        let shelf = scan().shelf;
        assert!(toggle_favorite(&paths, &shelf[0]).unwrap());
        std::fs::write(&raw, data).unwrap();
        let grouped = scan().shelf;
        assert_eq!(grouped.len(), 1);
        assert_eq!(grouped[0].duplicate_paths.len(), 1);
        assert!(grouped[0].favorite);
        assert_eq!(build_candidates(&paths).len(), 1);
        remember(&paths, &zip).unwrap();
        std::fs::remove_file(&zip).unwrap();
        assert_eq!(relink_missing_rom(&paths, &zip, &raw).unwrap(), expected);
        assert_eq!(discover(&paths)[0].path, raw);
    }

    #[test]
    fn zip_invalid_replacement_clears_identity_and_reports_once_per_path() {
        let temp = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(temp.path()));
        let folder = paths.roms_dir();
        std::fs::create_dir_all(folder).unwrap();
        let zip = folder.join("sample.zip");
        let mut data = vec![1; 128];
        data[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        let mut bytes = crate::zip_fixture::build_zip(&[("inner.z64", &data, 0)]);
        std::fs::write(&zip, &bytes).unwrap();
        remember(&paths, &zip).unwrap();
        let scan = || run_index_pass(&paths, 1, &AtomicBool::new(false), || {}).unwrap();
        assert!(discover(&paths).is_empty());
        assert!(build_candidates(&paths).is_empty());
        assert_eq!(scan().shelf.len(), 1);
        let sig = shallow_folder_signature(&paths);
        let time = std::fs::metadata(&zip).unwrap().modified().unwrap();
        let second = time.duration_since(UNIX_EPOCH).unwrap();
        let new_time = UNIX_EPOCH
            + std::time::Duration::new(second.as_secs(), second.subsec_nanos() ^ 1_000_000);
        bytes[55] ^= 1;
        std::fs::write(&zip, &bytes).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&zip)
            .unwrap()
            .set_modified(new_time)
            .unwrap();
        assert_ne!(sig, shallow_folder_signature(&paths));
        assert!(discover(&paths).is_empty());
        assert!(build_candidates(&paths).is_empty());
        let bad = scan();
        assert!(bad.shelf.is_empty());
        assert_eq!(bad.rejected_archives, 1);
        assert_eq!(bad.archive_examples.len(), 1);
        assert!(!load_index(&paths).entries.contains_key(&zip));
        for n in 0..4 {
            std::fs::write(folder.join(format!("bad{n}.zip")), b"PK\x03\x04").unwrap();
        }
        std::fs::write(
            folder.join("other.zip"),
            crate::zip_fixture::build_zip(&[("notes", b"ok", 0)]),
        )
        .unwrap();
        let bad = scan();
        assert_eq!(bad.rejected_archives, 5);
        assert_eq!(bad.archive_examples.len(), 3);
        assert!(bad.shelf.is_empty());
    }

    #[test]
    fn f8_async_folder_scan_cancellation_stops_stale_pass_deterministically() {
        use std::sync::mpsc;

        let profile = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(profile.path()));
        let folder = tempfile::tempdir().unwrap();
        write_synthetic_rom(&folder.path().join("one.z64"), "z64", 0x21);
        write_synthetic_rom(&folder.path().join("two.z64"), "z64", 0x22);
        add(&paths, &[folder.path().to_path_buf()]).unwrap();
        assert_eq!(user_added_folders(&paths), [folder.path().to_path_buf()]);

        let indexer = LibraryIndexer::new(paths.clone());
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let (gen1_done_tx, gen1_done_rx) = mpsc::channel();
        let entered_once = Arc::new(AtomicBool::new(false));
        let entered_once_hook = Arc::clone(&entered_once);

        let gen1 = indexer.refresh_with_hook(
            move || {
                let _ = gen1_done_tx.send(());
            },
            move || {
                if !entered_once_hook.swap(true, Ordering::AcqRel) {
                    let _ = entered_tx.send(());
                    let _ = release_rx.lock().unwrap().recv();
                }
            },
        );
        assert_eq!(gen1, 1);
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("worker reached per-file hook");

        // Trigger a new folder scan (generation 2), which cancels generation 1 cooperatively.
        let (gen2_done_tx, gen2_done_rx) = mpsc::channel();
        let gen2 = indexer.refresh(move || {
            let _ = gen2_done_tx.send(());
        });
        assert_eq!(gen2, 2);
        // Release gen 1 after cancellation; it must exit without overwriting gen 2.
        let _ = release_tx.send(());
        gen2_done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("gen 2 completed");
        assert!(
            gen1_done_rx
                .recv_timeout(std::time::Duration::from_millis(100))
                .is_err(),
            "cancelled generation 1 must not publish completion"
        );
        let snap = indexer.snapshot();
        assert_eq!(snap.generation, 2);
        assert!(!snap.indexing);
        assert_eq!(snap.shelf.len(), 2);

        // Removing a folder cleanly updates added-roms.json, and unmounted folders stay removable.
        let unmounted = folder.path().join("disconnected-drive");
        add(&paths, std::slice::from_ref(&unmounted)).unwrap();
        assert!(user_added_folders(&paths).contains(&unmounted));
        remove_added(&paths, &unmounted).unwrap();
        remove_added(&paths, folder.path()).unwrap();
        assert!(user_added_folders(&paths).is_empty());
    }

    #[test]
    fn f8_canonical_duplicate_grouping_favorites_local_cover_fallback_repair_and_isolation() {
        use std::sync::mpsc;

        let profile_a = tempfile::tempdir().unwrap();
        let profile_b = tempfile::tempdir().unwrap();
        let paths_a = ProfilePaths::resolve(Some(profile_a.path()));
        let paths_b = ProfilePaths::resolve(Some(profile_b.path()));

        // Isolated profile must never scan ~/ROMs.
        assert_eq!(game_folders(&paths_a), [paths_a.roms_dir().to_path_buf()]);

        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        // Identical ROM stored in .z64 and byte-swapped .v64 across two folders -> 1 canonical entry.
        let rom_z64 = dir_a.path().join("Skyline Drift.z64");
        let rom_v64 = dir_b.path().join("Skyline Drift (Alt).v64");
        // Distinct ROM with a different seed stays separate.
        let rom_other = dir_a.path().join("Canyon Run.z64");
        write_synthetic_rom(&rom_z64, "z64", 0x31);
        write_synthetic_rom(&rom_v64, "v64", 0x31);
        write_synthetic_rom(&rom_other, "z64", 0x32);

        remember(&paths_a, &rom_z64).unwrap();
        add(&paths_a, &[dir_a.path().to_path_buf(), dir_b.path().to_path_buf()]).unwrap();

        let indexer_a = LibraryIndexer::new(paths_a.clone());
        let run_sync = |indexer: &LibraryIndexer| {
            let (tx, rx) = mpsc::channel();
            indexer.refresh(move || {
                let _ = tx.send(());
            });
            rx.recv_timeout(std::time::Duration::from_secs(5))
                .expect("index pass completed");
            indexer.snapshot()
        };

        let snap = run_sync(&indexer_a);
        assert_eq!(snap.shelf.len(), 2, "identical z64+v64 collapse into one canonical card");
        let skyline = snap
            .shelf
            .iter()
            .find(|r| r.path == rom_z64)
            .expect("primary copy kept");
        assert!(skyline.canonical_sha256.is_some());
        assert_eq!(skyline.duplicate_paths, [rom_v64.clone()]);
        assert!(skyline.detail().contains("2 copies"));

        // Favorites & opt-in local custom cover artwork with fallback.
        assert!(toggle_favorite(&paths_a, skyline).unwrap());
        let cover_png = profile_a.path().join("custom.png");
        let rgba = vec![0x77u8; 16 * 16 * 4];
        std::fs::write(
            &cover_png,
            fn64_render_wgpu::texture_pack::encode_rgba8_png(16, 16, &rgba).unwrap(),
        )
        .unwrap();
        let bad_png = profile_a.path().join("broken.png");
        std::fs::write(&bad_png, b"not png").unwrap();
        assert!(set_custom_cover(&paths_a, skyline, &bad_png).is_err());

        let decoded = set_custom_cover(&paths_a, skyline, &cover_png).unwrap();
        let snap_with_cover = run_sync(&indexer_a);
        let skyline_fav = snap_with_cover
            .shelf
            .iter()
            .find(|r| r.path == rom_z64)
            .unwrap();
        assert!(skyline_fav.favorite);
        assert_eq!(
            snap_with_cover
                .covers
                .get(&skyline_fav.preference_key())
                .map(|img| img.id),
            Some(decoded.id)
        );

        std::fs::write(&cover_png, b"corrupted").unwrap();
        let imported = skyline_fav.custom_cover_path.as_ref().unwrap();
        assert_ne!(imported, &cover_png);
        assert!(run_sync(&indexer_a)
            .covers
            .contains_key(&skyline_fav.preference_key()));
        std::fs::write(imported, b"corrupted").unwrap();
        let snap_fallback = run_sync(&indexer_a);
        assert!(!snap_fallback
            .covers
            .contains_key(&skyline_fav.preference_key()));
        clear_custom_cover(&paths_a, skyline_fav).unwrap();

        // Isolated profile B sees zero favorites, covers, or entries from profile A.
        let indexer_b = LibraryIndexer::new(paths_b.clone());
        let snap_b = run_sync(&indexer_b);
        assert!(snap_b.shelf.is_empty());
        assert!(snap_b.covers.is_empty());

        // Moved-file repair: move `rom_z64` and remove the `.v64` duplicate, then verify
        // manual relink refuses a mismatched ROM and succeeds on the exact moved file.
        std::fs::remove_file(&rom_v64).unwrap();
        let moved_dir = tempfile::tempdir().unwrap();
        let moved_path = moved_dir.path().join("Skyline Drift Relocated.z64");
        std::fs::rename(&rom_z64, &moved_path).unwrap();

        let missing_shelf = discover(&paths_a);
        let missing_entry = missing_shelf.iter().find(|r| r.path == rom_z64).unwrap();
        assert!(!missing_entry.available);

        // Wrong ROM identity is refused loudly.
        let wrong_err = relink_missing_rom(&paths_a, &rom_z64, &rom_other).unwrap_err();
        assert!(wrong_err.contains("does not match"), "{wrong_err}");

        // Exact moved ROM identity relinks cleanly and preserves favorite status.
        relink_missing_rom(&paths_a, &rom_z64, &moved_path).unwrap();
        let repaired = run_sync(&indexer_a);
        let relinked = repaired
            .shelf
            .iter()
            .find(|r| r.path == moved_path)
            .expect("moved ROM relinked into shelf");
        assert!(relinked.available);
        assert!(relinked.favorite, "favorite survives moved-file relink");

        // Automatic relink during async folder scan when a remembered ROM moves into a watched folder.
        let auto_dest = dir_b.path().join("Skyline Auto Moved.z64");
        std::fs::rename(&moved_path, &auto_dest).unwrap();
        let auto_snap = run_sync(&indexer_a);
        assert_eq!(auto_snap.auto_relinked, 1);
        let auto_found = auto_snap
            .shelf
            .iter()
            .find(|r| r.path == auto_dest)
            .expect("auto-relinked ROM present");
        assert!(auto_found.available);
        assert!(auto_found.favorite);
    }

    #[test]
    fn f8_b3_concurrent_favorite_survives_background_index_and_short_sha_relink_is_safe() {
        use std::sync::mpsc;

        let profile = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(profile.path()));
        let folder = tempfile::tempdir().unwrap();
        let rom_a = folder.path().join("Merge One.z64");
        let rom_b = folder.path().join("Merge Two.z64");
        write_synthetic_rom(&rom_a, "z64", 0x41);
        write_synthetic_rom(&rom_b, "z64", 0x42);
        add(&paths, &[folder.path().to_path_buf()]).unwrap();

        // Start a background scan and pause mid-pass while the UI toggles a
        // favorite concurrently; lock-merged save must preserve the favorite.
        let indexer = LibraryIndexer::new(paths.clone());
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let (done_tx, done_rx) = mpsc::channel();
        let entered_once = Arc::new(AtomicBool::new(false));
        let entered_once_hook = Arc::clone(&entered_once);

        indexer.refresh_with_hook(
            move || {
                let _ = done_tx.send(());
            },
            move || {
                if !entered_once_hook.swap(true, Ordering::AcqRel) {
                    let _ = entered_tx.send(());
                    let _ = release_rx.lock().unwrap().recv();
                }
            },
        );
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("indexer paused mid-scan");

        let pre_shelf = discover(&paths);
        let target = pre_shelf.iter().find(|r| r.path == rom_a).unwrap();
        assert!(toggle_favorite(&paths, target).unwrap());

        let _ = release_tx.send(());
        done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("indexer completed");
        let snap = indexer.snapshot();
        let merged = snap.shelf.iter().find(|r| r.path == rom_a).unwrap();
        assert!(
            merged.favorite,
            "concurrent UI favorite must survive background index save"
        );
        assert!(merged.canonical_sha256.is_some());

        // Shallow folder signature stays stable when nothing changed.
        let sig1 = shallow_folder_signature(&paths);
        let sig2 = shallow_folder_signature(&paths);
        assert_eq!(sig1, sig2);

        // Corrupted short SHA-256 in library-index.json must fail cleanly without panicking.
        let missing = folder.path().join("ghost.z64");
        let mut bad_index = load_index(&paths);
        bad_index.entries.insert(
            missing.clone(),
            IndexedFile {
                sha256: "abc".to_owned(),
                sha1: None,
                stamp: FileStamp {
                    size_bytes: 0x2000,
                    modified_unix_secs: 1,
                    modified_subsec_nanos: None,
                },
            },
        );
        save_index(&paths, &bad_index).unwrap();
        let err = relink_missing_rom(&paths, &missing, &rom_b).unwrap_err();
        assert!(err.contains("expected abc"), "{err}");
    }

    #[test]
    fn exact_sha_manifest_homebrew_and_toml_overrides_drive_clean_titles_and_genres() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(dir.path()));
        std::fs::create_dir_all(paths.roms_dir()).unwrap();

        let rom_art = paths.roms_dir().join("raw_header_racer (USA) [!].z64");
        let rom_hb = paths.roms_dir().join("hb_puzzle_v1.z64");
        let rom_plain = paths.roms_dir().join("Lantern_Harbor_(U)_[!].z64");
        std::fs::write(&rom_art, b"rom-art").unwrap();
        std::fs::write(&rom_hb, b"rom-hb").unwrap();
        std::fs::write(&rom_plain, b"rom-plain").unwrap();

        let sha_art = "11".repeat(32);
        let sha_hb = "22".repeat(32);
        let sha_plain = "33".repeat(32);
        record_indexed_rom(&paths, &rom_art, &sha_art).unwrap();
        record_indexed_homebrew(&paths, &rom_hb, &sha_hb, "Blocks Flash", "Puzzle").unwrap();
        record_indexed_rom(&paths, &rom_plain, &sha_plain).unwrap();

        let cache_dir = paths.roms_dir().with_file_name("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let manifest = serde_json::json!({
            "version": 1,
            "entries": [
                {
                    "sha256": sha_art,
                    "title": "Alpenglow Grand Prix",
                    "genre": "Racing",
                    "year": 1998,
                    "developer": "Alpenglow Studio",
                    "players": "1-4P",
                    "summary": "Alpine kart circuits with four-player split-screen.",
                    "boxart_url": "https://example.invalid/art.png"
                },
                {
                    "code": "XXXX",
                    "title": "Must Not Match Unrelated",
                    "genre": "WrongGenre",
                    "year": 1997,
                    "developer": "Wrong Studio",
                    "players": "1P",
                    "summary": "Must never attach by fuzzy code match.",
                    "boxart_url": "https://example.invalid/other.png"
                }
            ]
        });
        std::fs::write(
            cache_dir.join("art-manifest.json"),
            manifest.to_string(),
        )
        .unwrap();

        // 1. Exact-SHA art manifest + homebrew metadata + tag-stripped fallback
        let shelf = discover(&paths);
        let find = |p: &Path| shelf.iter().find(|r| r.path == p).unwrap();
        let art_item = find(&rom_art);
        assert_eq!(art_item.title, "Alpenglow Grand Prix");
        assert_eq!(art_item.raw_title, "raw header racer");
        assert_eq!(art_item.genre.as_deref(), Some("Racing"));
        assert_eq!(art_item.year, Some(1998));
        assert_eq!(art_item.developer.as_deref(), Some("Alpenglow Studio"));
        assert_eq!(art_item.players.as_deref(), Some("1-4P"));
        assert_eq!(
            art_item.summary.as_deref(),
            Some("Alpine kart circuits with four-player split-screen.")
        );

        let hb_item = find(&rom_hb);
        assert_eq!(hb_item.title, "Blocks Flash");
        assert_eq!(hb_item.genre.as_deref(), Some("Puzzle"));
        assert_eq!(hb_item.year, None);
        assert_eq!(hb_item.developer, None);

        let plain_item = find(&rom_plain);
        assert_eq!(plain_item.title, "Lantern Harbor");
        assert_eq!(plain_item.genre, None);
        assert_eq!(plain_item.year, None);
        assert_eq!(plain_item.players, None);
        assert_eq!(plain_item.summary, None);

        // 2. Per-game fn64.toml rename and genre override win over catalog entries.
        crate::video_config::save_game_title(
            paths.config_dir(),
            &sha_art,
            Some("My Favorite Racer"),
        )
        .unwrap();
        crate::video_config::save_game_genre(paths.config_dir(), &sha_art, Some("Sports"))
            .unwrap();
        let overridden = discover(&paths);
        let art_over = overridden.iter().find(|r| r.path == rom_art).unwrap();
        assert_eq!(art_over.title, "My Favorite Racer");
        assert_eq!(art_over.custom_title.as_deref(), Some("My Favorite Racer"));
        assert_eq!(art_over.genre.as_deref(), Some("Sports"));
        assert_eq!(art_over.raw_title, "raw header racer");

        // 3. Clearing overrides falls back cleanly to exact-SHA art manifest.
        crate::video_config::save_game_title(paths.config_dir(), &sha_art, None).unwrap();
        crate::video_config::save_game_genre(paths.config_dir(), &sha_art, None).unwrap();
        let restored = discover(&paths);
        let art_restored = restored.iter().find(|r| r.path == rom_art).unwrap();
        assert_eq!(art_restored.title, "Alpenglow Grand Prix");
        assert_eq!(art_restored.genre.as_deref(), Some("Racing"));
    }

    #[test]
    fn curated_title_for_sha_matches_shelf_precedence_and_shares_homebrew_across_players() {
        let dir = tempfile::tempdir().unwrap();
        let household = ProfilePaths::resolve(Some(dir.path()));
        let player2 = household.player(&dir.path().join("profiles/player-0123456789abcdef"));
        std::fs::create_dir_all(household.roms_dir()).unwrap();

        let rom_a = household.roms_dir().join("Junkrunner 64.z64");
        let rom_b = household.roms_dir().join("Orbit Dash.z64");
        std::fs::write(&rom_a, b"rom-a").unwrap();
        std::fs::write(&rom_b, b"rom-b").unwrap();

        let sha_a = "aa".repeat(32);
        let sha_b = "bb".repeat(32);
        let sha_unknown = "cc".repeat(32);

        assert_eq!(curated_title_for_sha(&household, "not-a-sha"), None);
        assert_eq!(curated_title_for_sha(&household, &sha_unknown), None);

        // Household install is visible to both household and secondary player.
        record_indexed_homebrew(&household, &rom_a, &sha_a, "Junkrunner 64", "Action").unwrap();
        assert_eq!(
            curated_title_for_sha(&household, &sha_a).as_deref(),
            Some("Junkrunner 64")
        );
        assert_eq!(
            curated_title_for_sha(&player2, &sha_a).as_deref(),
            Some("Junkrunner 64")
        );

        // Secondary player install is mirrored into shared household homebrew metadata
        // without sharing personal favorites.
        record_indexed_homebrew(&player2, &rom_b, &sha_b, "Orbit Dash", "Racing").unwrap();
        let p2_shelf = discover(&player2);
        let p2_b = p2_shelf.iter().find(|r| r.path == rom_b).unwrap();
        assert!(toggle_favorite(&player2, p2_b).unwrap());
        assert_eq!(
            curated_title_for_sha(&household, &sha_b).as_deref(),
            Some("Orbit Dash")
        );
        assert!(!load_index(&household).favorites.contains(&sha_b));

        // Exact-SHA art manifest beats homebrew metadata; fn64.toml override beats both.
        let cache_dir = household.roms_dir().with_file_name("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let manifest = serde_json::json!({
            "version": 1,
            "entries": [{
                "sha256": sha_a,
                "title": "Junkrunner 64 DX",
                "boxart_url": "https://example.invalid/jr.png"
            }]
        });
        std::fs::write(cache_dir.join("art-manifest.json"), manifest.to_string()).unwrap();
        assert_eq!(
            curated_title_for_sha(&household, &sha_a).as_deref(),
            Some("Junkrunner 64 DX")
        );

        crate::video_config::save_game_title(
            household.config_dir(),
            &sha_a,
            Some("Custom Junkrunner"),
        )
        .unwrap();
        assert_eq!(
            curated_title_for_sha(&household, &sha_a).as_deref(),
            Some("Custom Junkrunner")
        );
        // Player 2 has its own config_dir so household fn64.toml rename does not bleed over.
        assert_eq!(
            curated_title_for_sha(&player2, &sha_a).as_deref(),
            Some("Junkrunner 64 DX")
        );
    }

    #[test]
    fn installed_homebrew_loads_cached_cover_offline_and_respects_custom_cover_precedence() {
        use sha2::{Digest, Sha256};

        let dir = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(dir.path()));
        std::fs::create_dir_all(paths.roms_dir()).unwrap();

        let mut rom_bytes = vec![0x11u8; 4096];
        rom_bytes[0..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        let rom_path = paths.roms_dir().join("Junkrunner 64.z64");
        std::fs::write(&rom_path, &rom_bytes).unwrap();
        let rom_sha = fn64_net::hex(&Sha256::digest(&rom_bytes));

        let hb_pixels = [24u8, 120, 210, 255].repeat(20 * 14);
        let hb_png =
            fn64_render_wgpu::texture_pack::encode_rgba8_png(20, 14, &hb_pixels).unwrap();
        let cover_sha = fn64_net::hex(&Sha256::digest(&hb_png));
        let hb_cache_dir = crate::homebrew::homebrew_covers_cache_dir(&paths);
        std::fs::create_dir_all(&hb_cache_dir).unwrap();
        std::fs::write(
            crate::homebrew::homebrew_cover_cache_path(&hb_cache_dir, &cover_sha).unwrap(),
            &hb_png,
        )
        .unwrap();

        record_indexed_homebrew_with_cover(
            &paths,
            &rom_path,
            &rom_sha,
            "Junkrunner 64",
            "3D Action-Adventure",
            Some(&cover_sha),
        )
        .unwrap();

        let cancel = AtomicBool::new(false);
        let snap = run_index_pass(&paths, 1, &cancel, || {}).expect("index pass");
        let shelf_rom = snap
            .shelf
            .iter()
            .find(|r| r.canonical_sha256.as_deref() == Some(rom_sha.as_str()))
            .expect("indexed homebrew on shelf");
        // Cached homebrew cover loads automatically offline without masquerading as a custom cover.
        assert!(shelf_rom.custom_cover_path.is_none());
        let loaded = snap
            .covers
            .get(&shelf_rom.preference_key())
            .expect("cached homebrew cover loaded for Home shelf");
        assert_eq!((loaded.width, loaded.height), (20, 14));
        assert_eq!(&loaded.rgba[0..4], &[24, 120, 210, 255]);

        // An explicit user custom cover takes precedence over the cached homebrew cover.
        let custom_pixels = [230u8, 50, 40, 255].repeat(16 * 16);
        let custom_png =
            fn64_render_wgpu::texture_pack::encode_rgba8_png(16, 16, &custom_pixels).unwrap();
        let custom_src = dir.path().join("custom.png");
        std::fs::write(&custom_src, &custom_png).unwrap();
        set_custom_cover(&paths, shelf_rom, &custom_src).unwrap();

        let snap2 = run_index_pass(&paths, 2, &cancel, || {}).expect("index pass 2");
        let loaded2 = snap2
            .covers
            .get(&shelf_rom.preference_key())
            .expect("user custom cover loaded");
        assert_eq!((loaded2.width, loaded2.height), (16, 16));
        assert_eq!(&loaded2.rgba[0..4], &[230, 50, 40, 255]);
    }

    #[test]
    fn sha1_only_art_manifest_populates_shelf_and_curated_launch_metadata_and_uninverts_title() {
        use sha2::{Digest, Sha256};

        let dir = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(dir.path()));
        std::fs::create_dir_all(paths.roms_dir()).unwrap();

        let mut rom_z64 = vec![0x24u8; 4096];
        rom_z64[0..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        rom_z64[0x20..0x34].copy_from_slice(b"STARLIGHT HARBOR    ");
        // Write a byte-swapped .v64 on disk to prove canonicalization matches .z64 sha1.
        let mut rom_v64 = rom_z64.clone();
        for pair in rom_v64.chunks_exact_mut(2) {
            pair.swap(0, 1);
        }
        let rom_path = paths.roms_dir().join("raw_dump (U) [!] (1).v64");
        std::fs::write(&rom_path, &rom_v64).unwrap();

        let expected_sha256 = fn64_net::hex(&Sha256::digest(&rom_z64));
        let expected_sha1 = crate::box_art::catalog_sha1(&rom_z64);

        let cache_dir = paths.roms_dir().with_file_name("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let manifest = serde_json::json!({
            "version": 1,
            "entries": [{
                "sha1": expected_sha1.to_uppercase(),
                "title": "Chronicle of Starlight, The - Moonrise",
                "genre": "Action-Adventure",
                "year": 1998,
                "developer": "Starlight Studio",
                "players": "1P",
                "summary": "Explore moonlit ruins with exact sha1 metadata fallback.",
                "boxart_url": "https://example.invalid/moonrise.png"
            }]
        });
        std::fs::write(cache_dir.join("art-manifest.json"), manifest.to_string()).unwrap();

        // Direct launch lookup works immediately from canonical ROM bytes before indexing.
        assert_eq!(
            curated_title_for_rom(&paths, &expected_sha256, Some(&expected_sha1)).as_deref(),
            Some("The Chronicle of Starlight - Moonrise")
        );

        // Background index pass records both sha256 and sha1 and populates shelf metadata.
        let cancel = AtomicBool::new(false);
        let snap = run_index_pass(&paths, 1, &cancel, || {}).expect("index pass");
        let item = snap
            .shelf
            .iter()
            .find(|r| r.path == rom_path)
            .expect("indexed ROM");
        assert_eq!(item.canonical_sha256.as_deref(), Some(expected_sha256.as_str()));
        assert_eq!(item.canonical_sha1.as_deref(), Some(expected_sha1.as_str()));
        assert_eq!(item.raw_title, "raw dump");
        assert_eq!(item.title, "The Chronicle of Starlight - Moonrise");
        assert_eq!(item.genre.as_deref(), Some("Action-Adventure"));
        assert_eq!(item.year, Some(1998));
        assert_eq!(item.developer.as_deref(), Some("Starlight Studio"));
        assert_eq!(item.players.as_deref(), Some("1P"));
        assert_eq!(
            item.summary.as_deref(),
            Some("Explore moonlit ruins with exact sha1 metadata fallback.")
        );

        // Once indexed, sha256-only callers also resolve via the cached sha1 in library-index.json.
        assert_eq!(
            curated_title_for_sha(&paths, &expected_sha256).as_deref(),
            Some("The Chronicle of Starlight - Moonrise")
        );
    }
}
