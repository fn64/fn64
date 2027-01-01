//! Profile-local cover selection. The shelf can resolve paths without doing
//! network I/O, then load pixels on its image worker with `load_cover_image`.
//! Only the configured index and its image URLs are requested. ROM identifiers
//! are matched locally and never appended to requests.

use super::*;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::sync::mpsc;
use std::time::Duration;

use fn64_net::{https_get_bytes, validate_https_url, HttpGetError};
use fn64_render_wgpu::texture_pack::decode_png_strict;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::game_identity::LocalCoverImage;
use crate::save_preview::downscale_rgba_box;

pub const DEFAULT_ART_MANIFEST_URL: &str = "https://fn64.app/art/index.json";
const REMOTE_LIMIT: usize = 4 * 1024 * 1024;
const IMPORT_LIMIT: usize = 16 * 1024 * 1024;
const REMOTE_EDGE: u32 = 640;
const CUSTOM_EDGE: u32 = 1024;
const INDEX_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BoxArtSettings {
    pub auto_fetch: bool,
    #[serde(deserialize_with = "deserialize_url")]
    pub manifest_url: String,
}

impl Default for BoxArtSettings {
    fn default() -> Self {
        Self {
            auto_fetch: true,
            manifest_url: DEFAULT_ART_MANIFEST_URL.to_owned(),
        }
    }
}

impl BoxArtSettings {
    fn file(paths: &ProfilePaths) -> PathBuf {
        paths.saves_dir().with_file_name("box-art.json")
    }
    pub fn load(paths: &ProfilePaths) -> Result<Self, BoxArtError> {
        match fs::read(Self::file(paths)) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }
    pub fn save(&self, paths: &ProfilePaths) -> Result<(), BoxArtError> {
        atomic_write(&Self::file(paths), &serde_json::to_vec(self)?)
    }
}

fn deserialize_url<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let url = String::deserialize(deserializer)?;
    validate_https_url(&url).map_err(serde::de::Error::custom)?;
    Ok(url)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RomArtKey {
    pub sha256: String,
    pub sha1: String,
    pub crc_pair: String,
    pub cart_code: Option<String>,
    pub header_title: String,
}

// FIPS 180-4 §§5.1.1 and 6.1, for catalog identity only.
pub(crate) struct CatalogSha1 {
    state: [u32; 5],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl CatalogSha1 {
    pub(crate) fn new() -> Self {
        Self {
            state: [
                0x6745_2301,
                0xefcd_ab89,
                0x98ba_dcfe,
                0x1032_5476,
                0xc3d2_e1f0,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn compress(state: &mut [u32; 5], block: &[u8; 64]) {
        let mut words = [0u32; 80];
        for (dst, src) in words.iter_mut().zip(block.as_chunks::<4>().0) {
            *dst = u32::from_be_bytes(*src);
        }
        for i in 16..80 {
            words[i] = (words[i - 3] ^ words[i - 8] ^ words[i - 14] ^ words[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = *state;
        for (i, &word) in words.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5a82_7999),
                20..=39 => (b ^ c ^ d, 0x6ed9_eba1),
                40..=59 => ((b & c) | (c & d) | (d & b), 0x8f1b_bcdc),
                _ => (b ^ c ^ d, 0xca62_c1d6),
            };
            let next = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(word);
            [a, b, c, d, e] = [next, a, b.rotate_left(30), c, d];
        }
        for (h, value) in state.iter_mut().zip([a, b, c, d, e]) {
            *h = h.wrapping_add(value);
        }
    }

    pub(crate) fn update(&mut self, mut bytes: &[u8]) {
        self.total_len = self.total_len.wrapping_add(bytes.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(bytes.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&bytes[..take]);
            self.buf_len += take;
            bytes = &bytes[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                Self::compress(&mut self.state, &block);
                self.buf_len = 0;
            }
        }
        let (blocks, rest) = bytes.as_chunks::<64>();
        for block in blocks {
            Self::compress(&mut self.state, block);
        }
        if !rest.is_empty() {
            self.buf[..rest.len()].copy_from_slice(rest);
            self.buf_len = rest.len();
        }
    }

    pub(crate) fn finish(mut self) -> String {
        let mut tail = [0u8; 128];
        let end = if self.buf_len < 56 { 64 } else { 128 };
        tail[..self.buf_len].copy_from_slice(&self.buf[..self.buf_len]);
        tail[self.buf_len] = 0x80;
        tail[end - 8..end].copy_from_slice(&(self.total_len.wrapping_mul(8)).to_be_bytes());
        for block in tail[..end].as_chunks::<64>().0 {
            Self::compress(&mut self.state, block);
        }
        fn64_net::hex(self.state.map(u32::to_be_bytes).as_flattened())
    }
}

pub(crate) fn catalog_sha1(bytes: &[u8]) -> String {
    let mut hasher = CatalogSha1::new();
    hasher.update(bytes);
    hasher.finish()
}

fn printable(byte: u8) -> bool {
    (b' '..=b'~').contains(&byte)
}

impl RomArtKey {
    pub fn from_path(path: &Path) -> Result<Self, BoxArtError> {
        let rom = fn64_rom_intake::ingest_rom_file(path)?;
        let header = &rom.bytes[..64]; // Intake guarantees a complete big-endian header.
        let code = &header[0x3b..0x3f];
        let header_title: String = header[0x20..0x34]
            .iter()
            .copied()
            .filter(|&b| printable(b))
            .map(char::from)
            .collect();
        Ok(Self {
            sha256: rom.sha256,
            sha1: catalog_sha1(&rom.bytes),
            crc_pair: format!(
                "{}:{}",
                fn64_net::hex(&header[0x10..0x14]),
                fn64_net::hex(&header[0x14..0x18])
            ),
            cart_code: code
                .iter()
                .copied()
                .all(printable)
                .then(|| code.iter().copied().map(char::from).collect()),
            header_title: header_title.trim().to_owned(),
        })
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ArtManifest {
    version: u32,
    entries: Vec<ArtManifestEntry>,
    // Private cache provenance keeps a change of provider from reusing the old
    // index. Do not persist a configured URL which may include query tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_sha256: Option<String>,
    #[serde(skip)]
    by_sha256: HashMap<String, usize>,
    #[serde(skip)]
    by_sha1: HashMap<String, usize>,
}

fn deserialize_optional_year<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u16>, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value
        .and_then(|v| v.as_u64())
        .and_then(|n| u16::try_from(n).ok())
        .filter(|&y| y > 0))
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ArtManifestEntry {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha1: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genre: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_year",
        skip_serializing_if = "Option::is_none"
    )]
    pub year: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub developer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub players: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(deserialize_with = "deserialize_url")]
    pub boxart_url: String,
}

impl ArtManifestEntry {
    fn valid(&self) -> bool {
        let has_key = self.sha256.is_some()
            || self.sha1.is_some()
            || self.crc.is_some()
            || self.code.is_some();
        has_key
            && self
                .sha256
                .as_ref()
                .is_none_or(|s| fn64_net::parse_hex::<32>(s).is_some())
            && self
                .sha1
                .as_ref()
                .is_none_or(|s| fn64_net::parse_hex::<20>(s).is_some())
            && self.crc.as_ref().is_none_or(|s| {
                s.split_once(':').is_some_and(|(a, b)| {
                    fn64_net::parse_hex::<4>(a).is_some() && fn64_net::parse_hex::<4>(b).is_some()
                })
            })
            && self
                .code
                .as_ref()
                .is_none_or(|s| s.len() == 4 && s.bytes().all(printable))
    }
}

impl ArtManifest {
    pub fn parse(bytes: &[u8]) -> Result<Self, BoxArtError> {
        let mut manifest: Self = serde_json::from_slice(bytes)?;
        if manifest.version != 1 || !manifest.entries.iter().all(ArtManifestEntry::valid) {
            return Err(BoxArtError::InvalidManifest);
        }
        manifest.rebuild_indices();
        Ok(manifest)
    }

    fn rebuild_indices(&mut self) {
        self.by_sha256.clear();
        self.by_sha1.clear();
        for (idx, entry) in self.entries.iter().enumerate() {
            if let Some(sha256) = &entry.sha256 {
                self.by_sha256
                    .entry(sha256.to_ascii_lowercase())
                    .or_insert(idx);
            }
            if let Some(sha1) = &entry.sha1 {
                self.by_sha1.entry(sha1.to_ascii_lowercase()).or_insert(idx);
            }
        }
    }

    pub fn lookup(&self, key: &RomArtKey) -> Option<&ArtManifestEntry> {
        let matches = |id: &Option<String>, value: &str| {
            id.as_ref().is_some_and(|s| s.eq_ignore_ascii_case(value))
        };
        self.lookup_exact_digest(&key.sha256, Some(&key.sha1))
            .or_else(|| self.entries.iter().find(|e| matches(&e.crc, &key.crc_pair)))
            .or_else(|| {
                let code = key.cart_code.as_ref()?;
                self.entries.iter().find(|e| e.code.as_ref() == Some(code))
            })
    }

    /// Exact-SHA256 metadata lookup used for clean display titles and genres.
    /// Never falls back to fuzzy code or header matches so unrelated ROMs are
    /// never mislabeled.
    pub fn lookup_exact_sha256(&self, sha256: &str) -> Option<&ArtManifestEntry> {
        let key = sha256.to_ascii_lowercase();
        self.by_sha256.get(&key).map(|&idx| &self.entries[idx])
    }

    /// Exact cryptographic-digest metadata lookup: prefers `sha256`, then
    /// falls back to exact `sha1` for catalog entries that omit `sha256`.
    /// Never falls back to fuzzy CRC, cart-code, or header matches.
    pub fn lookup_exact_digest(
        &self,
        sha256: &str,
        sha1: Option<&str>,
    ) -> Option<&ArtManifestEntry> {
        self.lookup_exact_sha256(sha256).or_else(|| {
            let key = sha1?.to_ascii_lowercase();
            self.by_sha1.get(&key).map(|&idx| &self.entries[idx])
        })
    }
}

/// Read the profile-local cached `art-manifest.json` without network I/O.
#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
pub fn load_cached_manifest(paths: &ProfilePaths) -> Option<ArtManifest> {
    let path = cache_dir(paths).join("art-manifest.json");
    let bytes = read_bounded(&path, REMOTE_LIMIT + 256).ok()?;
    ArtManifest::parse(&bytes).ok()
}

fn read_bounded(path: &Path, limit: usize) -> Result<Vec<u8>, BoxArtError> {
    let mut options = fs::File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected a regular file").into());
    }
    if meta.len() > limit as u64 {
        return Err(BoxArtError::TooLarge(limit));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(BoxArtError::TooLarge(limit));
    }
    Ok(bytes)
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), BoxArtError> {
    staged_file(path, bytes)?
        .persist(path)
        .map_err(|e| e.error)?;
    Ok(())
}

fn decode_cover(bytes: &[u8], max_edge: u32) -> Result<LocalCoverImage, BoxArtError> {
    let image = decode_png_strict(bytes)?;
    let (w, h) = (image.width(), image.height());
    let edge = w.max(h);
    let scaled = |dim: u32| ((dim * max_edge + edge / 2) / edge).max(1);
    let (width, height, rgba) = if edge > max_edge {
        let (width, height) = (scaled(w), scaled(h));
        let pixels = downscale_rgba_box(image.rgba8(), w, h, width, height)
            .expect("strict decoder returned a complete RGBA raster");
        (width, height, pixels)
    } else {
        (w, h, image.rgba8().to_vec())
    };
    let hash = Sha256::new()
        .chain_update(width.to_be_bytes())
        .chain_update(height.to_be_bytes())
        .chain_update(&rgba)
        .finalize();
    Ok(LocalCoverImage {
        id: u64::from_le_bytes(hash[..8].try_into().unwrap()).max(1),
        width,
        height,
        rgba: rgba.into(),
    })
}

#[cfg(target_os = "macos")]
fn transcode(bytes: &[u8], extension: &str) -> Result<Vec<u8>, BoxArtError> {
    let dir = tempfile::tempdir()?;
    let input = dir.path().join(format!("input.{extension}"));
    let output = dir.path().join("output.png");
    // Give the converter only the checked bytes, even if the source path changes.
    fs::write(&input, bytes)?;
    // sips -Z also enlarges small sources. Only pass it when the source needs
    // shrinking, before materializing a potentially huge intermediate PNG.
    let dimensions = std::process::Command::new("/usr/bin/sips")
        .args(["-g", "pixelWidth", "-g", "pixelHeight"])
        .arg(&input)
        .output()?;
    let properties = String::from_utf8_lossy(&dimensions.stdout);
    let dimension = |name: &str| {
        properties
            .lines()
            .find_map(|line| line.trim().strip_prefix(name)?.trim().parse::<u32>().ok())
            .filter(|&n| n > 0)
            .ok_or(BoxArtError::Conversion)
    };
    let edge = dimension("pixelWidth:")?.max(dimension("pixelHeight:")?);
    let mut convert = std::process::Command::new("/usr/bin/sips");
    convert.args(["-s", "format", "png"]);
    if edge > CUSTOM_EDGE {
        convert.arg("-Z").arg(CUSTOM_EDGE.to_string());
    }
    let status = convert
        .arg(input)
        .arg("--out")
        .arg(&output)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    if !status.success() {
        return Err(BoxArtError::Conversion);
    }
    read_bounded(&output, IMPORT_LIMIT)
}

/// Decode a selected path off the UI thread, including sidecars.
pub fn load_cover_image(path: &Path) -> Result<LocalCoverImage, BoxArtError> {
    let bytes = read_bounded(path, IMPORT_LIMIT)?;
    #[cfg(target_os = "macos")]
    if let Some(ext) = path
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
    {
        if matches!(ext.as_str(), "jpg" | "jpeg" | "webp" | "heic") {
            return decode_cover(&transcode(&bytes, &ext)?, CUSTOM_EDGE);
        }
    }
    decode_cover(&bytes, CUSTOM_EDGE)
}

fn save_image(path: &Path, image: &LocalCoverImage) -> Result<(), BoxArtError> {
    atomic_write(
        path,
        &encode_rgba8_png(image.width, image.height, &image.rgba)?,
    )
}

pub fn import_custom_cover(
    paths: &ProfilePaths,
    sha256: &str,
    source_image_path: &Path,
) -> Result<PathBuf, BoxArtError> {
    let path = CoverPaths::new(paths, sha256)?.custom;
    save_image(&path, &load_cover_image(source_image_path)?)?;
    Ok(path)
}

pub fn clear_custom_cover(paths: &ProfilePaths, sha256: &str) -> Result<bool, BoxArtError> {
    match fs::remove_file(CoverPaths::new(paths, sha256)?.custom) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

pub struct CoverUpdate {
    pub sha256: String,
    pub result: Result<Option<PathBuf>, BoxArtError>,
}

pub struct CoverScan {
    pub generation: u64,
    pub games: Vec<(String, PathBuf)>,
}

pub fn library_worker(
    paths: &ProfilePaths,
    settings: BoxArtSettings,
    deliver: impl Fn(u64, String, LocalCoverImage) + Send + 'static,
) -> Result<mpsc::Sender<CoverScan>, BoxArtError> {
    let mut manager = BoxArtManager::new(paths, settings)?;
    let (tx, rx) = mpsc::channel::<CoverScan>();
    std::thread::Builder::new()
        .name("fn64-cover-library".into())
        .spawn(move || {
            let mut pending = HashSet::new();
            let mut scan = CoverScan {
                generation: 0,
                games: vec![],
            };
            let mut work = std::collections::VecDeque::new();
            loop {
                let timeout = if work.is_empty() {
                    Duration::from_millis(60)
                } else {
                    Duration::ZERO
                };
                let next = if work.is_empty() && pending.is_empty() {
                    rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
                } else {
                    rx.recv_timeout(timeout)
                };
                match next {
                    Ok(new) => {
                        scan = rx.try_iter().last().unwrap_or(new);
                        work = scan.games.iter().cloned().collect();
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                loop {
                    match manager.try_recv() {
                        Ok(Some(update)) => {
                            pending.remove(&update.sha256);
                            match update.result {
                                Ok(Some(_)) => {
                                    if let Some(game) =
                                        scan.games.iter().find(|(sha, _)| sha == &update.sha256)
                                    {
                                        work.push_front(game.clone());
                                    }
                                }
                                Err(e) => eprintln!("[fn64-shell] cover download: {e}"),
                                Ok(None) => {}
                            }
                        }
                        Ok(None) => break,
                        Err(e) => {
                            eprintln!("[fn64-shell] cover worker: {e}");
                            return;
                        }
                    }
                }
                let Some((sha, path)) = work.pop_front() else {
                    continue;
                };
                let result = (|| -> Result<(), BoxArtError> {
                    let files = CoverPaths::new(&manager.paths, &sha)?;
                    let local = match files.local(&path) {
                        Some(file) => Some(file),
                        None if manager
                            .fetch
                            .as_ref()
                            .is_some_and(|q| !q.scheduled.contains(&sha)) =>
                        {
                            let key = RomArtKey::from_path(&path)?;
                            if key.sha256 != sha {
                                return Err(BoxArtError::InvalidDigest);
                            }
                            let local = manager.resolve_cover(&key, &path)?;
                            if local.is_none()
                                && manager
                                    .fetch
                                    .as_ref()
                                    .is_some_and(|q| q.scheduled.contains(&sha))
                            {
                                pending.insert(sha.clone());
                            }
                            local
                        }
                        None => None,
                    };
                    if let Some(file) = local {
                        deliver(scan.generation, sha, load_cover_image(&file)?);
                    }
                    Ok(())
                })();
                if let Err(e) = result {
                    eprintln!("[fn64-shell] cover lookup: {e}");
                }
            }
        })?;
    Ok(tx)
}

struct FetchQueue {
    requests: mpsc::SyncSender<RomArtKey>,
    updates: mpsc::Receiver<CoverUpdate>,
    scheduled: HashSet<String>,
}

/// One manager per profile/settings snapshot. Recreate on opt-out or provider
/// changes. Dropping the receiver stops the worker without waiting on network I/O.
pub struct BoxArtManager {
    paths: ProfilePaths,
    fetch: Option<FetchQueue>,
}

impl BoxArtManager {
    pub fn new(paths: &ProfilePaths, settings: BoxArtSettings) -> Result<Self, BoxArtError> {
        validate_https_url(&settings.manifest_url)?;
        let fetch = if settings.auto_fetch {
            let (requests, jobs) = mpsc::sync_channel::<RomArtKey>(256);
            let (results, updates) = mpsc::channel();
            let paths = paths.clone();
            std::thread::Builder::new()
                .name("fn64-box-art".into())
                .spawn(move || {
                    let mut worker = FetchWorker::default();
                    for key in jobs {
                        let result = worker.fetch(&paths, &settings.manifest_url, &key);
                        if results
                            .send(CoverUpdate {
                                sha256: key.sha256,
                                result,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                })?;
            Some(FetchQueue {
                requests,
                updates,
                scheduled: HashSet::new(),
            })
        } else {
            None
        };
        Ok(Self {
            paths: paths.clone(),
            fetch,
        })
    }

    /// Custom file, sidecar, then cache. A miss returns immediately for
    /// procedural rendering. Each ROM is scheduled at most once per session.
    pub fn resolve_cover(
        &mut self,
        key: &RomArtKey,
        rom: &Path,
    ) -> Result<Option<PathBuf>, BoxArtError> {
        let files = CoverPaths::new(&self.paths, &key.sha256)?;
        if let Some(path) = files.local(rom) {
            return Ok(Some(path));
        }
        if let Some(queue) = &mut self.fetch {
            if !queue.scheduled.contains(&key.sha256) {
                match queue.requests.try_send(key.clone()) {
                    Ok(()) => {
                        queue.scheduled.insert(key.sha256.clone());
                    }
                    Err(mpsc::TrySendError::Full(_)) => {} // Next shelf refresh retries.
                    Err(mpsc::TrySendError::Disconnected(_)) => {
                        return Err(BoxArtError::WorkerStopped)
                    }
                }
            }
        }
        Ok(None)
    }

    /// Resolve the path again on completion. A custom cover may have been
    /// imported while the remote image was in flight.
    pub fn try_recv(&self) -> Result<Option<CoverUpdate>, BoxArtError> {
        let Some(queue) = &self.fetch else {
            return Ok(None);
        };
        match queue.updates.try_recv() {
            Ok(update) => Ok(Some(update)),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => Err(BoxArtError::WorkerStopped),
        }
    }
}

#[derive(Default)]
struct FetchWorker {
    manifest: Option<ArtManifest>,
    missing: HashSet<String>,
}

impl FetchWorker {
    fn get(&mut self, url: &str) -> Result<Option<Vec<u8>>, BoxArtError> {
        if self.missing.contains(url) {
            return Ok(None);
        }
        match https_get_bytes(url, REMOTE_LIMIT, TIMEOUT) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(HttpGetError::Status(404)) => {
                self.missing.insert(url.to_owned());
                Ok(None)
            }
            Err(e) => Err(e.into()),
        }
    }

    fn load_manifest(
        &mut self,
        paths: &ProfilePaths,
        url: &str,
    ) -> Result<Option<ArtManifest>, BoxArtError> {
        let path = cache_dir(paths).join("art-manifest.json");
        let source = fn64_net::hex(&Sha256::digest(url.as_bytes()));
        let stale = match read_bounded(&path, REMOTE_LIMIT + 256)
            .and_then(|bytes| ArtManifest::parse(&bytes))
        {
            Ok(index) if index.source_sha256.as_ref().is_none_or(|s| *s == source) => {
                if fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|mtime| mtime.elapsed().ok())
                    .is_some_and(|age| age < INDEX_TTL)
                {
                    return Ok(Some(index));
                }
                Some(index)
            }
            _ => None,
        };
        let mut index = match self
            .get(url)
            .and_then(|bytes| bytes.as_deref().map(ArtManifest::parse).transpose())
        {
            Ok(Some(index)) => index,
            Ok(None) => return Ok(stale),
            Err(error) if stale.is_some() => {
                eprintln!("[fn64-shell] using cached cover index: {error}");
                return Ok(stale);
            }
            Err(error) => return Err(error),
        };
        index.source_sha256 = Some(source);
        atomic_write(&path, &serde_json::to_vec(&index)?)?;
        Ok(Some(index))
    }

    fn fetch(
        &mut self,
        paths: &ProfilePaths,
        url: &str,
        key: &RomArtKey,
    ) -> Result<Option<PathBuf>, BoxArtError> {
        if self.manifest.is_none() {
            self.manifest = self.load_manifest(paths, url)?;
        }
        let Some(entry) = self.manifest.as_ref().and_then(|m| m.lookup(key)) else {
            return Ok(None);
        };
        let image_url = entry.boxart_url.clone();
        fn64_net::validate_resource_url(url, &image_url)?;
        let Some(bytes) = self.get(&image_url)? else {
            return Ok(None);
        };
        let image = decode_cover(&bytes, REMOTE_EDGE)?;
        let path = CoverPaths::new(paths, &key.sha256)?.cached;
        save_image(&path, &image)?;
        Ok(Some(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{BufRead, BufReader};
    use std::net::{TcpListener, TcpStream};
    use std::thread;

    const PIXEL: [u8; 4] = [8, 35, 126, 255];
    const WAIT: Duration = Duration::from_secs(5);

    fn profile() -> (tempfile::TempDir, ProfilePaths) {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(dir.path()));
        (dir, paths)
    }

    fn key() -> RomArtKey {
        RomArtKey {
            sha256: "ab".repeat(32),
            sha1: "cd".repeat(20),
            crc_pair: "00001111:22223333".into(),
            cart_code: Some("-".repeat(4)),
            header_title: "Starlight Harbor".into(),
        }
    }

    fn png(w: u32, h: u32) -> Vec<u8> {
        encode_rgba8_png(w, h, &PIXEL.repeat((w * h) as usize)).unwrap()
    }

    #[test]
    fn zip_cover_worker_prefers_the_outer_sidecar_over_cached_art() {
        let (dir, paths) = profile();
        let mut bytes = vec![0; 128];
        bytes[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        let archive = dir.path().join("outer.zip");
        let zip = crate::zip_fixture::build_zip(&[
            ("inner.z64", &bytes, 8),
            ("inner.png", &png(8, 8), 0),
        ]);
        fs::write(&archive, zip).unwrap();
        let key = RomArtKey::from_path(&archive).unwrap();
        save_boot_title_fallback(&paths, &key.sha256, &PIXEL, 1, 1).unwrap();
        fs::write(archive.with_extension("png"), png(3, 2)).unwrap();
        let (tx, rx) = mpsc::channel();
        let worker = library_worker(
            &paths,
            BoxArtSettings {
                auto_fetch: false,
                ..Default::default()
            },
            move |_, sha, image| {
                tx.send((sha, image)).unwrap();
            },
        )
        .unwrap();
        worker
            .send(CoverScan {
                generation: 1,
                games: vec![(key.sha256.clone(), archive)],
            })
            .unwrap();
        let (sha, image) = rx.recv_timeout(WAIT).unwrap();
        assert_eq!(sha, key.sha256);
        assert_eq!((image.width, image.height), (3, 2));
    }

    #[test]
    fn library_worker_decodes_offline_title_art_on_refresh() {
        let (dir, paths) = profile();
        let key = key();
        save_boot_title_fallback(&paths, &key.sha256, &PIXEL, 1, 1).unwrap();
        let (tx, rx) = mpsc::channel();
        let sender = library_worker(
            &paths,
            BoxArtSettings {
                auto_fetch: false,
                ..Default::default()
            },
            move |generation, sha, image| {
                tx.send((generation, sha, image)).unwrap();
            },
        )
        .unwrap();
        sender
            .send(CoverScan {
                generation: 5,
                games: vec![(key.sha256.clone(), dir.path().join("test.z64"))],
            })
            .unwrap();
        let (generation, sha, image) = rx.recv_timeout(WAIT).unwrap();
        assert_eq!(generation, 5);
        assert_eq!(sha, key.sha256);
        assert_eq!(&*image.rgba, &PIXEL);
    }

    #[test]
    fn catalog_digest_handles_full_blocks_and_two_block_padding() {
        assert_eq!(
            catalog_sha1(b"abc"),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            catalog_sha1(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
        assert_eq!(
            catalog_sha1(&vec![b'a'; 1_000_000]),
            "34aa973cd4c4daa4f61eeb2bdbad27316534016f"
        );
        // Streaming chunked updates match single-shot hashing across boundary sizes.
        for len in [0usize, 1, 55, 56, 63, 64, 65, 127, 128, 129, 1025] {
            let data: Vec<u8> = (0..len).map(|i| (i * 31 + 7) as u8).collect();
            let mut streaming = CatalogSha1::new();
            for chunk in data.chunks(17) {
                streaming.update(chunk);
            }
            assert_eq!(streaming.finish(), catalog_sha1(&data), "len={len}");
        }
    }

    #[test]
    fn all_three_rom_orders_have_the_same_normalized_art_key() {
        let (dir, _) = profile();
        let mut rom = [0; 128];
        rom[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        rom[0x10..0x18].copy_from_slice(&[0, 0, 17, 17, 34, 34, 51, 51]);
        rom[0x20..0x34].copy_from_slice(b"  Starlight Harbor  ");
        rom[0x3b..0x3f].fill(b'-');
        let expected = RomArtKey {
            sha256: fn64_net::hex(&Sha256::digest(rom)),
            sha1: catalog_sha1(&rom),
            ..key()
        };
        for (ext, step) in [("z64", 1), ("v64", 2), ("n64", 4)] {
            let path = dir.path().join("sample").with_extension(ext);
            let mut bytes = rom;
            for block in bytes.chunks_exact_mut(step) {
                block.reverse();
            }
            fs::write(&path, bytes).unwrap();
            assert_eq!(RomArtKey::from_path(&path).unwrap(), expected);
        }
        rom[0x3b] = 0xff;
        let path = dir.path().join("other.z64");
        fs::write(&path, rom).unwrap();
        assert_eq!(RomArtKey::from_path(&path).unwrap().cart_code, None);
    }

    #[test]
    fn lookup_prefers_sha256_then_sha1_only_then_crc_then_code() {
        let mut rom = key();
        let data = json!({"version":1, "entries":[
            {"code":"-".repeat(4),"title":"serial","boxart_url":"https://example.invalid/d"},
            {"crc":rom.crc_pair,"title":"pair","boxart_url":"https://example.invalid/c"},
            {"sha1":rom.sha1.to_uppercase(),"title":"catalog","boxart_url":"https://example.invalid/b"},
            {"sha256":rom.sha256,"title":"exact","boxart_url":"https://example.invalid/a"}
        ]});
        let index = ArtManifest::parse(data.to_string().as_bytes()).unwrap();
        assert_eq!(index.lookup(&rom).unwrap().title, "exact");
        rom.sha256 = "00".repeat(32);
        assert_eq!(index.lookup(&rom).unwrap().title, "catalog");
        rom.sha1 = "00".repeat(20);
        assert_eq!(index.lookup(&rom).unwrap().title, "pair");
        rom.crc_pair = "00000000:00000000".into();
        assert_eq!(index.lookup(&rom).unwrap().title, "serial");
        rom.cart_code = None;
        assert!(index.lookup(&rom).is_none());
    }

    #[test]
    fn auto_fetch_defaults_on_persists_opt_out_and_validates_both_url_sources() {
        let (dir, paths) = profile();
        let settings: BoxArtSettings = toml::from_str("").unwrap();
        assert!(settings.auto_fetch);
        let settings = BoxArtSettings {
            auto_fetch: false,
            ..settings
        };
        settings.save(&paths).unwrap();
        assert_eq!(BoxArtSettings::load(&paths).unwrap(), settings);
        assert_eq!(settings.manifest_url, DEFAULT_ART_MANIFEST_URL);
        let mut manager = BoxArtManager::new(&paths, settings).unwrap();
        assert_eq!(
            manager
                .resolve_cover(&key(), &dir.path().join("sample.z64"))
                .unwrap(),
            None
        );
        assert!(manager.fetch.is_none());
        assert!(!cache_dir(&paths).exists());
        let enabled = BoxArtSettings {
            auto_fetch: true,
            manifest_url: "http://localhost:8010/index".into(),
        };
        assert_eq!(
            toml::from_str::<BoxArtSettings>(&toml::to_string(&enabled).unwrap()).unwrap(),
            enabled
        );
        assert!(toml::from_str::<BoxArtSettings>("manifest_url='http://example.invalid'").is_err());
        for data in [
            json!({"version":2,"entries":[]}),
            json!({"version":1,"entries":[{"code":"-".repeat(4),"title":"a","boxart_url":"http://example.invalid"}]}),
            json!({"version":1,"entries":[{"sha1":"bad","title":"a","boxart_url":"https://example.invalid"}]}),
            json!({"version":1,"entries":[{"title":"a","boxart_url":"https://example.invalid"}]}),
        ] {
            assert!(ArtManifest::parse(data.to_string().as_bytes()).is_err());
        }
    }

    #[test]
    fn custom_then_sidecar_then_cached_then_title_while_offline() {
        let (dir, paths) = profile();
        let rom = dir.path().join("sample.z64");
        let key = key();
        let sha = &key.sha256;
        let mut manager = BoxArtManager::new(
            &paths,
            BoxArtSettings {
                auto_fetch: false,
                ..Default::default()
            },
        )
        .unwrap();
        let local = || CoverPaths::new(&paths, sha).unwrap();
        let side = rom.with_extension("png");
        fs::write(&side, png(8, 4)).unwrap();
        let custom = import_custom_cover(&paths, sha, &side).unwrap();
        assert_eq!(custom, dir.path().join("covers").join(format!("{sha}.png")));
        assert!(!save_boot_title_fallback(&paths, sha, &PIXEL, 1, 1).unwrap());
        assert!(!local().cached.exists());
        let cache = local().cached;
        let remote = png(3, 2);
        atomic_write(&cache, &remote).unwrap();
        assert_eq!(manager.resolve_cover(&key, &rom).unwrap(), Some(custom));
        assert!(clear_custom_cover(&paths, sha).unwrap());
        assert!(!clear_custom_cover(&paths, sha).unwrap());
        assert_eq!(
            manager.resolve_cover(&key, &rom).unwrap(),
            Some(side.clone())
        );
        fs::remove_file(&side).unwrap();
        assert_eq!(
            manager.resolve_cover(&key, &rom).unwrap(),
            Some(cache.clone())
        );
        assert!(!save_boot_title_fallback(&paths, sha, &PIXEL, 1, 1).unwrap());
        assert_eq!(fs::read(&cache).unwrap(), remote);
        fs::remove_file(&cache).unwrap();
        fs::write(&side, png(5, 2)).unwrap();
        assert!(!save_boot_title_fallback_for_rom(&paths, sha, &rom, &PIXEL, 1, 1).unwrap());
        fs::remove_file(&side).unwrap();
        assert!(save_boot_title_fallback(&paths, sha, &PIXEL, 1, 1).unwrap());
        assert!(!save_boot_title_fallback(&paths, sha, &[0; 4], 1, 1).unwrap());
        assert_eq!(&*load_cover_image(&cache).unwrap().rgba, &PIXEL);
        assert_eq!(manager.resolve_cover(&key, &rom).unwrap(), Some(cache));
    }

    #[test]
    fn fetch_published_during_title_preparation_is_never_overwritten() {
        let (_dir, paths) = profile();
        let cache = CoverPaths::new(&paths, &key().sha256).unwrap().cached;
        let title = staged_file(&cache, &png(4, 2)).unwrap();
        let fetched = png(6, 3);
        atomic_write(&cache, &fetched).unwrap();
        assert!(!publish_title(title, &cache).unwrap());
        assert_eq!(fs::read(cache).unwrap(), fetched);
    }

    #[test]
    fn import_bounds_digest_and_bytes_before_atomic_replacement() {
        let (dir, paths) = profile();
        let source = dir.path().join("cover.png");
        let sha = key().sha256;
        fs::write(&source, png(1280, 160)).unwrap();
        let path = import_custom_cover(&paths, &sha, &source).unwrap();
        let image = load_cover_image(&path).unwrap();
        assert_eq!((image.width, image.height), (1024, 128));
        assert_eq!(&image.rgba[..4], &PIXEL);
        assert!(matches!(
            clear_custom_cover(&paths, "../escape"),
            Err(BoxArtError::InvalidDigest)
        ));
        fs::write(&source, [png(2, 2), vec![0]].concat()).unwrap();
        assert!(matches!(
            import_custom_cover(&paths, &sha, &source),
            Err(BoxArtError::Png(_))
        ));
        fs::File::create(&source)
            .unwrap()
            .set_len(IMPORT_LIMIT as u64 + 1)
            .unwrap();
        assert!(matches!(
            import_custom_cover(&paths, &sha, &source),
            Err(BoxArtError::TooLarge(IMPORT_LIMIT))
        ));
        assert_eq!(load_cover_image(&path).unwrap(), image);
        fs::write(&source, png(2, 1)).unwrap();
        import_custom_cover(&paths, &sha, &source).unwrap();
        assert_ne!(load_cover_image(&path).unwrap().id, image.id);
        assert!(clear_custom_cover(&paths, &sha).unwrap());
        assert!(!path.exists());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_converts_a_synthetic_jpeg_before_import() {
        let (dir, paths) = profile();
        let source = dir.path().join("source.png");
        let jpeg = source.with_extension("jpg");
        fs::write(&source, png(32, 16)).unwrap();
        let out = std::process::Command::new("/usr/bin/sips")
            .args(["-s", "format", "jpeg"])
            .arg(source)
            .arg("--out")
            .arg(&jpeg)
            .output()
            .unwrap();
        assert!(out.status.success());
        let path = import_custom_cover(&paths, &key().sha256, &jpeg).unwrap();
        let image = load_cover_image(&path).unwrap();
        assert_eq!((image.width, image.height), (32, 16));
    }

    fn request(listener: &TcpListener, target: &str) -> TcpStream {
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        let mut lines = BufReader::new(&stream).lines();
        assert_eq!(
            lines.next().unwrap().unwrap(),
            format!("GET {target} HTTP/1.1")
        );
        for line in lines {
            let header = line.unwrap();
            if header.is_empty() {
                break;
            }
            assert!(!header.to_ascii_lowercase().starts_with("referer:"));
        }
        stream
    }

    fn serve(mut stream: TcpStream, body: &[u8]) {
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .unwrap();
        stream.write_all(body).unwrap();
    }

    fn loopback() -> (TcpListener, BoxArtSettings, Vec<u8>) {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", server.local_addr().unwrap());
        let settings = BoxArtSettings {
            auto_fetch: true,
            manifest_url: format!("{base}/index.json"),
        };
        let manifest = json!({"version":1,"entries":[{
            "code":"-".repeat(4),"title":"Starlight Harbor","boxart_url":format!("{base}/art.png")
        }]})
        .to_string()
        .into_bytes();
        (server, settings, manifest)
    }

    fn result(manager: &BoxArtManager) -> Result<Option<PathBuf>, BoxArtError> {
        let update = manager
            .fetch
            .as_ref()
            .unwrap()
            .updates
            .recv_timeout(WAIT)
            .unwrap();
        update.result
    }

    #[test]
    fn public_index_cannot_request_a_loopback_image() {
        let (_dir, paths) = profile();
        let (server, _, index) = loopback();
        atomic_write(&cache_dir(&paths).join("art-manifest.json"), &index).unwrap();
        assert!(matches!(
            FetchWorker::default().fetch(&paths, DEFAULT_ART_MANIFEST_URL, &key()),
            Err(BoxArtError::Http(HttpGetError::InvalidUrl))
        ));
        server.set_nonblocking(true).unwrap();
        assert_eq!(
            server.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn expired_index_refreshes_and_survives_an_offline_start() {
        let (_dir, paths) = profile();
        let (server, settings, index) = loopback();
        let path = cache_dir(&paths).join("art-manifest.json");
        let expire = || {
            fs::File::open(&path)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - INDEX_TTL)
                .unwrap()
        };
        atomic_write(&path, br#"{"version":1,"entries":[]}"#).unwrap();
        expire();
        let responder = thread::spawn(move || serve(request(&server, "/index.json"), &index));
        let load = || {
            FetchWorker::default()
                .load_manifest(&paths, &settings.manifest_url)
                .unwrap()
                .unwrap()
        };
        assert!(load().lookup(&key()).is_some());
        responder.join().unwrap();
        expire();
        assert!(load().lookup(&key()).is_some());
    }

    #[test]
    fn worker_returns_before_download_and_custom_wins_during_fetch() {
        let (dir, paths) = profile();
        let rom = dir.path().join("sample.z64");
        let (server, settings, index) = loopback();
        let (allow, wait) = mpsc::channel();
        let responder = thread::spawn(move || {
            serve(request(&server, "/index.json"), &index);
            let stream = request(&server, "/art.png");
            wait.recv_timeout(WAIT).unwrap();
            serve(stream, &png(800, 100));
        });
        let mut manager = BoxArtManager::new(&paths, settings.clone()).unwrap();
        let key = key();
        for _ in 0..3 {
            assert!(manager.resolve_cover(&key, &rom).unwrap().is_none());
        }
        assert!(manager.try_recv().unwrap().is_none());
        let source = dir.path().join("chosen.png");
        fs::write(&source, png(16, 32)).unwrap();
        let custom = import_custom_cover(&paths, &key.sha256, &source).unwrap();
        allow.send(()).unwrap();
        let path = result(&manager).unwrap().unwrap();
        responder.join().unwrap();
        assert_eq!(
            path,
            dir.path()
                .join("cache/covers")
                .join(format!("{}.png", key.sha256))
        );
        let image = load_cover_image(&path).unwrap();
        assert_eq!((image.width, image.height), (640, 80));
        assert_eq!(manager.resolve_cover(&key, &rom).unwrap(), Some(custom));
        clear_custom_cover(&paths, &key.sha256).unwrap();
        assert_eq!(manager.resolve_cover(&key, &rom).unwrap(), Some(path));
        assert!(FetchWorker::default()
            .load_manifest(&paths, &settings.manifest_url)
            .unwrap()
            .unwrap()
            .lookup(&key)
            .is_some());
    }

    #[test]
    fn worker_rejects_oversized_and_non_image_responses_without_cache_files() {
        for oversized in [true, false] {
            let (dir, paths) = profile();
            let (server, settings, index) = loopback();
            let responder = thread::spawn(move || {
                serve(request(&server, "/index.json"), &index);
                let mut stream = request(&server, "/art.png");
                if oversized {
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                        REMOTE_LIMIT + 1
                    )
                    .unwrap();
                } else {
                    serve(stream, b"<html>invalid image</html>");
                }
            });
            let mut manager = BoxArtManager::new(&paths, settings).unwrap();
            assert!(manager
                .resolve_cover(&key(), &dir.path().join("sample.z64"))
                .unwrap()
                .is_none());
            let err = result(&manager).unwrap_err();
            if oversized {
                assert!(matches!(
                    err,
                    BoxArtError::Http(HttpGetError::TooLarge(REMOTE_LIMIT))
                ));
            } else {
                assert!(matches!(err, BoxArtError::Png(_)));
            }
            responder.join().unwrap();
            assert!(!cache_dir(&paths).join("covers").exists());
        }
    }

    #[test]
    fn cached_manifest_and_missing_image_are_shared_by_revisions() {
        let (dir, paths) = profile();
        let (server, settings, index) = loopback();
        atomic_write(&cache_dir(&paths).join("art-manifest.json"), &index).unwrap();
        let responder = thread::spawn(move || {
            request(&server, "/art.png")
                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
        });
        let mut manager = BoxArtManager::new(&paths, settings).unwrap();
        let mut rom = key();
        for sha in ["01".repeat(32), "02".repeat(32)] {
            rom.sha256 = sha;
            assert!(manager
                .resolve_cover(&rom, &dir.path().join("sample.z64"))
                .unwrap()
                .is_none());
            assert!(result(&manager).unwrap().is_none());
        }
        responder.join().unwrap();
        assert!(!cache_dir(&paths).join("covers").exists());
    }

    #[test]
    fn art_manifest_parses_optional_genre_and_lookup_exact_sha256_never_fuzzes() {
        let sha = "ab".repeat(32);
        let data = json!({
            "version": 1,
            "entries": [
                {
                    "sha256": sha.to_uppercase(),
                    "title": "Alpenglow Grand Prix",
                    "genre": "Racing",
                    "year": 1998,
                    "developer": "Alpenglow Studio",
                    "players": "1-4P",
                    "summary": "High-speed alpine kart racing with four-player split-screen circuits.",
                    "boxart_url": "https://example.invalid/a.png"
                },
                {
                    "code": "ABCD",
                    "title": "Code Only Entry",
                    "boxart_url": "https://example.invalid/b.png"
                }
            ]
        });
        let manifest = ArtManifest::parse(data.to_string().as_bytes()).unwrap();
        let exact = manifest.lookup_exact_sha256(&sha).unwrap();
        assert_eq!(exact.title, "Alpenglow Grand Prix");
        assert_eq!(exact.genre.as_deref(), Some("Racing"));
        assert_eq!(exact.year, Some(1998));
        assert_eq!(exact.developer.as_deref(), Some("Alpenglow Studio"));
        assert_eq!(exact.players.as_deref(), Some("1-4P"));
        assert_eq!(
            exact.summary.as_deref(),
            Some("High-speed alpine kart racing with four-player split-screen circuits.")
        );
        assert!(manifest.lookup_exact_sha256(&"cd".repeat(32)).is_none());
        // Legacy cached entries omitting enriched metadata deserialize cleanly as None.
        let legacy = &manifest.entries[1];
        assert_eq!(legacy.genre, None);
        assert_eq!(legacy.year, None);
        assert_eq!(legacy.developer, None);
        assert_eq!(legacy.players, None);
        assert_eq!(legacy.summary, None);

        // Round-trip through JSON preserves enriched metadata and omits None fields.
        let round_trip = ArtManifest::parse(&serde_json::to_vec(&manifest).unwrap()).unwrap();
        let rt_exact = round_trip.lookup_exact_sha256(&sha).unwrap();
        assert_eq!(rt_exact.year, Some(1998));
        assert_eq!(rt_exact.developer.as_deref(), Some("Alpenglow Studio"));
        assert_eq!(rt_exact.players.as_deref(), Some("1-4P"));
        assert_eq!(
            rt_exact.summary.as_deref(),
            Some("High-speed alpine kart racing with four-player split-screen circuits.")
        );
    }

    #[test]
    fn art_manifest_ignores_malformed_or_out_of_range_year_values() {
        let data = json!({
            "version": 1,
            "entries": [
                { "code": "AAA1", "title": "StrYear", "year": "1998", "boxart_url": "https://example.invalid/1.png" },
                { "code": "AAA2", "title": "FltYear", "year": 1998.5, "boxart_url": "https://example.invalid/2.png" },
                { "code": "AAA3", "title": "BigYear", "year": 99999, "boxart_url": "https://example.invalid/3.png" },
                { "code": "AAA4", "title": "ZeroYear", "year": 0, "boxart_url": "https://example.invalid/4.png" }
            ]
        });
        let manifest = ArtManifest::parse(data.to_string().as_bytes()).unwrap();
        assert!(manifest.entries.iter().all(|e| e.year.is_none()));
    }

    #[test]
    fn lookup_exact_digest_falls_back_to_sha1_without_fuzzy_crc_or_code_matches() {
        let sha256_a = "11".repeat(32);
        let sha256_b = "22".repeat(32);
        let sha1_b = "33".repeat(20);
        let data = json!({
            "version": 1,
            "entries": [
                {
                    "sha256": sha256_a,
                    "sha1": sha1_b,
                    "title": "Exact Sha256 Winner",
                    "boxart_url": "https://example.invalid/a.png"
                },
                {
                    "sha1": sha1_b.to_uppercase(),
                    "title": "Chronicle of Amber, The - Dawn",
                    "genre": "Adventure",
                    "year": 1998,
                    "developer": "Amber Works",
                    "players": "1P",
                    "summary": "A synthetic sha1-only catalog entry.",
                    "boxart_url": "https://example.invalid/b.png"
                },
                {
                    "crc": "00001111:22223333",
                    "code": "ABCD",
                    "title": "Fuzzy Only Entry",
                    "boxart_url": "https://example.invalid/c.png"
                }
            ]
        });
        let manifest = ArtManifest::parse(data.to_string().as_bytes()).unwrap();
        // Exact sha256 wins over sha1 when both are present.
        assert_eq!(
            manifest
                .lookup_exact_digest(&sha256_a, Some(&sha1_b))
                .unwrap()
                .title,
            "Exact Sha256 Winner"
        );
        // When sha256 misses, exact sha1 (case-insensitive) resolves the sha1-only entry.
        let sha1_only = json!({
            "version": 1,
            "entries": [
                {
                    "sha1": sha1_b.to_uppercase(),
                    "title": "Chronicle of Amber, The - Dawn",
                    "genre": "Adventure",
                    "year": 1998,
                    "boxart_url": "https://example.invalid/b.png"
                },
                {
                    "crc": "00001111:22223333",
                    "code": "ABCD",
                    "title": "Fuzzy Only Entry",
                    "boxart_url": "https://example.invalid/c.png"
                }
            ]
        });
        let sha1_manifest = ArtManifest::parse(sha1_only.to_string().as_bytes()).unwrap();
        assert!(sha1_manifest.lookup_exact_sha256(&sha256_b).is_none());
        let matched = sha1_manifest
            .lookup_exact_digest(&sha256_b, Some(&sha1_b))
            .unwrap();
        assert_eq!(matched.title, "Chronicle of Amber, The - Dawn");
        assert_eq!(matched.genre.as_deref(), Some("Adventure"));
        assert_eq!(matched.year, Some(1998));
        // Unmatched sha256 + unmatched/absent sha1 never falls back to CRC or cart code.
        assert!(sha1_manifest
            .lookup_exact_digest(&sha256_b, Some(&"44".repeat(20)))
            .is_none());
        assert!(sha1_manifest.lookup_exact_digest(&sha256_b, None).is_none());
    }
}
