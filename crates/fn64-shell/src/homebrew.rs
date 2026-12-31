//! Curated Free Open-Source Games catalog fetch, streaming SHA-256 verification,
//! and atomic no-clobber install into the shared ROMs folder (`#1280`).
//!
//! Security & privacy invariants:
//! - Zero network requests at startup; only runs on explicit user action.
//! - HTTPS-only catalog fetch (`https://fn64.app/homebrew/index.json`) with no
//!   redirects in production.
//! - HTTPS-only pinned download URLs with strict host allowlist checked on the
//!   initial URL and every redirect hop, hard 64 MiB ceiling, and streaming
//!   SHA-256 verification into a hidden temp file in `roms_dir` before atomic
//!   move (zero partial writes on hash mismatch, size limit, or cancel).
//! - Supports direct `.z64` and single-game `.zip` (validated via
//!   `fn64_rom_intake::fingerprint_rom_file`).

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use fn64_net::{
    https_get_stream_with_policy, https_get_with_policy, validate_url_with_policy, HttpGetError,
    HttpPolicy,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tempfile::{NamedTempFile, PathPersistError, TempPath};

pub const DEFAULT_CATALOG_URL: &str = "https://fn64.app/homebrew/index.json";
pub const MAX_CATALOG_BYTES: usize = 64 * 1024;
pub const MAX_DOWNLOAD_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_COVER_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_CATALOG_ENTRIES: usize = 32;
pub const CATALOG_TIMEOUT: Duration = Duration::from_secs(10);
pub const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(90);
pub const COVER_TIMEOUT: Duration = Duration::from_secs(10);
const DOWNLOAD_MAX_ATTEMPTS: usize = 2;
const DOWNLOAD_RETRY_BACKOFF: Duration = Duration::from_millis(300);
const DOWNLOAD_TOTAL_TIMEOUT: Duration = Duration::from_secs(180);
pub const STAGING_PREFIX: &str = ".fn64-homebrew-tmp-";
pub const COVER_STAGING_PREFIX: &str = ".fn64-homebrew-cover-tmp-";
pub const COVER_STAGING_STALE_AGE: Duration = Duration::from_secs(600);

pub const CATALOG_ALLOWED_HOSTS: &[&str] = &["fn64.app"];
pub const COVER_ALLOWED_HOSTS: &[&str] = CATALOG_ALLOWED_HOSTS;
pub const DOWNLOAD_ALLOWED_HOSTS: &[&str] = &[
    "github.com",
    "raw.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "objects.githubusercontent.com",
];

pub const fn production_catalog_policy() -> HttpPolicy<'static> {
    HttpPolicy {
        allowed_hosts: CATALOG_ALLOWED_HOSTS,
        max_redirects: 0,
        allow_loopback_http: false,
        require_standard_https_port: true,
    }
}

pub const fn production_cover_policy() -> HttpPolicy<'static> {
    HttpPolicy {
        allowed_hosts: COVER_ALLOWED_HOSTS,
        max_redirects: 0,
        allow_loopback_http: false,
        require_standard_https_port: true,
    }
}

pub const fn production_download_policy() -> HttpPolicy<'static> {
    HttpPolicy {
        allowed_hosts: DOWNLOAD_ALLOWED_HOSTS,
        max_redirects: 3,
        allow_loopback_http: false,
        require_standard_https_port: true,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HomebrewFormat {
    Z64,
    Zip,
}

impl HomebrewFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Z64 => "z64",
            Self::Zip => "zip",
        }
    }

    pub const fn extension(self) -> &'static str {
        self.as_str()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct RawCatalog {
    version: u32,
    entries: Vec<HomebrewEntry>,
}

const fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct HomebrewEntry {
    pub id: String,
    pub title: String,
    pub author: String,
    pub genre: String,
    #[serde(default)]
    pub summary: Option<String>,
    pub license: String,
    pub license_url: String,
    pub source_url: String,
    pub url: String,
    pub bytes: u64,
    /// Exact lowercase 64-char SHA-256 of the downloaded wire bytes (`.z64` or `.zip`).
    pub sha256: String,
    /// Exact lowercase 64-char SHA-256 of the normalized inner `.z64` ROM.
    /// Defaults to `sha256` when omitted on direct `.z64` entries.
    #[serde(default)]
    pub rom_sha256: Option<String>,
    pub format: HomebrewFormat,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Optional HTTPS cover art PNG URL (`https://fn64.app/homebrew/covers/<id>.png`).
    /// Ignored unless paired with a valid 64-hex `cover_sha256`.
    #[serde(default)]
    pub cover_url: Option<String>,
    /// Exact lowercase 64-char SHA-256 of the cover PNG bytes.
    #[serde(default)]
    pub cover_sha256: Option<String>,
}

impl HomebrewEntry {
    pub fn expected_rom_sha256(&self) -> &str {
        self.rom_sha256.as_deref().unwrap_or(&self.sha256)
    }

    /// Return the verified `(cover_url, cover_sha256)` pair only when both are
    /// present and the digest is a valid lowercase 64-hex SHA-256.
    pub fn validated_cover(&self) -> Option<(&str, &str)> {
        let url = self.cover_url.as_deref()?;
        let sha = self.cover_sha256.as_deref()?;
        (!url.is_empty() && is_lowercase_sha256(sha)).then_some((url, sha))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledHomebrew {
    pub id: String,
    pub title: String,
    pub genre: String,
    pub path: PathBuf,
    pub rom_sha256: String,
    pub bytes: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum HomebrewError {
    #[error("network request failed: {0}")]
    Http(#[from] HttpGetError),
    #[error("catalog JSON is invalid: {0}")]
    Json(#[from] serde_json::Error),
    #[error("catalog validation failed: {0}")]
    InvalidCatalog(String),
    #[error("download size {actual} bytes does not match expected {expected} bytes")]
    LengthMismatch { expected: u64, actual: u64 },
    #[error("SHA-256 verification failed (expected {expected}, got {actual})")]
    DigestMismatch { expected: String, actual: String },
    #[error("ROM content SHA-256 mismatch (expected {expected}, got {actual})")]
    RomDigestMismatch { expected: String, actual: String },
    #[error("ROM validation failed: {0}")]
    Intake(#[from] fn64_rom_intake::RomIntakeError),
    #[error("cover image decode failed: {0}")]
    Cover(#[from] crate::box_art::BoxArtError),
    #[error("download cancelled")]
    Cancelled,
    #[error("filesystem error: {0}")]
    Io(#[from] io::Error),
}

fn is_valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 48
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !id.starts_with('-')
        && !id.ends_with('-')
}

fn is_clean_text(text: &str, max_len: usize) -> bool {
    let trimmed = text.trim();
    !trimmed.is_empty()
        && trimmed.len() <= max_len
        && trimmed
            .bytes()
            .all(|b| (0x20..=0x7E).contains(&b))
}

fn is_valid_spdx(license: &str) -> bool {
    !license.is_empty()
        && license.len() <= 48
        && license
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'+'))
}

fn is_lowercase_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Parse and strictly validate a `version: 1` homebrew catalog JSON payload.
pub fn parse_catalog(
    raw_bytes: &[u8],
    download_policy: HttpPolicy<'_>,
) -> Result<Vec<HomebrewEntry>, HomebrewError> {
    if raw_bytes.len() > MAX_CATALOG_BYTES {
        return Err(HomebrewError::Http(HttpGetError::TooLarge(
            MAX_CATALOG_BYTES,
        )));
    }
    let catalog: RawCatalog = serde_json::from_slice(raw_bytes)?;
    if catalog.version != 1 {
        return Err(HomebrewError::InvalidCatalog(format!(
            "unsupported catalog version {}",
            catalog.version
        )));
    }
    if catalog.entries.len() > MAX_CATALOG_ENTRIES {
        return Err(HomebrewError::InvalidCatalog(format!(
            "catalog has {} entries (max {})",
            catalog.entries.len(),
            MAX_CATALOG_ENTRIES
        )));
    }
    let metadata_url_policy = HttpPolicy {
        allowed_hosts: &[],
        max_redirects: 0,
        allow_loopback_http: download_policy.allow_loopback_http,
        require_standard_https_port: download_policy.require_standard_https_port,
    };
    let cover_url_policy = HttpPolicy {
        allowed_hosts: if download_policy.allow_loopback_http {
            &[]
        } else {
            COVER_ALLOWED_HOSTS
        },
        max_redirects: 0,
        allow_loopback_http: download_policy.allow_loopback_http,
        require_standard_https_port: download_policy.require_standard_https_port,
    };
    let mut seen_ids = HashSet::new();
    let mut seen_wire_hashes = HashSet::new();
    let mut seen_rom_hashes = HashSet::new();
    let mut enabled = Vec::new();

    for mut entry in catalog.entries {
        if !is_valid_id(&entry.id) {
            return Err(HomebrewError::InvalidCatalog(format!(
                "invalid game id {:?}",
                entry.id
            )));
        }
        if !seen_ids.insert(entry.id.clone()) {
            return Err(HomebrewError::InvalidCatalog(format!(
                "duplicate game id {}",
                entry.id
            )));
        }
        if !is_clean_text(&entry.title, 80)
            || !is_clean_text(&entry.author, 80)
            || !is_clean_text(&entry.genre, 48)
            || entry
                .summary
                .as_deref()
                .is_some_and(|s| !is_clean_text(s, 160))
        {
            return Err(HomebrewError::InvalidCatalog(format!(
                "invalid metadata text for {}",
                entry.id
            )));
        }
        if !is_valid_spdx(&entry.license) {
            return Err(HomebrewError::InvalidCatalog(format!(
                "invalid SPDX license for {}",
                entry.id
            )));
        }
        validate_url_with_policy(&entry.license_url, metadata_url_policy)?;
        validate_url_with_policy(&entry.source_url, metadata_url_policy)?;
        validate_url_with_policy(&entry.url, download_policy)?;
        if entry.bytes < 64 || entry.bytes > MAX_DOWNLOAD_BYTES as u64 {
            return Err(HomebrewError::InvalidCatalog(format!(
                "invalid byte size {} for {}",
                entry.bytes, entry.id
            )));
        }
        if entry.format == HomebrewFormat::Z64 && entry.bytes % 4 != 0 {
            return Err(HomebrewError::InvalidCatalog(format!(
                "z64 size {} is not 4-byte aligned for {}",
                entry.bytes, entry.id
            )));
        }
        if !is_lowercase_sha256(&entry.sha256) {
            return Err(HomebrewError::InvalidCatalog(format!(
                "invalid sha256 for {}",
                entry.id
            )));
        }
        if let Some(rom_sha) = &entry.rom_sha256 {
            if !is_lowercase_sha256(rom_sha) {
                return Err(HomebrewError::InvalidCatalog(format!(
                    "invalid rom_sha256 for {}",
                    entry.id
                )));
            }
            if entry.format == HomebrewFormat::Z64 && rom_sha != &entry.sha256 {
                return Err(HomebrewError::InvalidCatalog(format!(
                    "z64 rom_sha256 must match sha256 for {}",
                    entry.id
                )));
            }
        }
        if !seen_wire_hashes.insert(entry.sha256.clone())
            || !seen_rom_hashes.insert(entry.expected_rom_sha256().to_owned())
        {
            return Err(HomebrewError::InvalidCatalog(format!(
                "duplicate digest for {}",
                entry.id
            )));
        }
        // Fail closed on cover art metadata: both cover_url and a valid 64-hex
        // cover_sha256 are required, and cover_url must pass the HTTPS/host
        // policy. Invalid or unverified cover fields are cleared rather than
        // blocking the game entry.
        match (entry.cover_url.as_deref(), entry.cover_sha256.as_deref()) {
            (None, None) => {}
            (Some(url), Some(sha))
                if is_lowercase_sha256(sha)
                    && validate_url_with_policy(url, cover_url_policy).is_ok() => {}
            _ => {
                crate::runtime_log::warn(
                    "homebrew",
                    format!("cover_metadata_ignored id={}", entry.id),
                );
                entry.cover_url = None;
                entry.cover_sha256 = None;
            }
        }
        if entry.enabled {
            enabled.push(entry);
        }
    }
    Ok(enabled)
}

/// Render a full diagnostic error chain for `HomebrewError` (category + display
/// + std::error::Error source chain) suitable for `fn64.log`.
pub(crate) fn format_error_chain(err: &HomebrewError) -> String {
    use std::error::Error as _;
    let kind = match err {
        HomebrewError::Http(_) => "http",
        HomebrewError::Json(_) => "json",
        HomebrewError::InvalidCatalog(_) => "invalid_catalog",
        HomebrewError::LengthMismatch { .. } => "length_mismatch",
        HomebrewError::DigestMismatch { .. } => "digest_mismatch",
        HomebrewError::RomDigestMismatch { .. } => "rom_digest_mismatch",
        HomebrewError::Intake(_) => "intake",
        HomebrewError::Cover(_) => "cover",
        HomebrewError::Cancelled => "cancelled",
        HomebrewError::Io(_) => "io",
    };
    if let HomebrewError::Intake(inner) = err {
        return format!(
            "kind=intake detail={}",
            crate::runtime_log::intake_error_kind(inner)
        );
    }
    let mut out = format!("kind={kind} msg={err}");
    let mut source = err.source();
    while let Some(cause) = source {
        out.push_str(" caused_by=");
        out.push_str(&cause.to_string());
        source = cause.source();
    }
    out
}

/// Fetch and validate the curated homebrew catalog on explicit user request.
pub fn fetch_catalog(
    catalog_url: &str,
    catalog_policy: HttpPolicy<'_>,
    download_policy: HttpPolicy<'_>,
    cancel: Arc<AtomicBool>,
) -> Result<Vec<HomebrewEntry>, HomebrewError> {
    let host = crate::runtime_log::sanitize_relay_host(catalog_url);
    let result = https_get_with_policy(
        catalog_url,
        MAX_CATALOG_BYTES,
        CATALOG_TIMEOUT,
        catalog_policy,
        cancel,
    )
    .map_err(|err| match err {
        HttpGetError::Cancelled => HomebrewError::Cancelled,
        other => HomebrewError::Http(other),
    })
    .and_then(|raw| parse_catalog(&raw, download_policy));
    match &result {
        Ok(entries) => crate::runtime_log::info(
            "homebrew",
            format!("catalog_fetch_ok host={host} entries={}", entries.len()),
        ),
        Err(HomebrewError::Cancelled) => {
            crate::runtime_log::warn("homebrew", format!("catalog_fetch_cancelled host={host}"));
        }
        Err(err) => crate::runtime_log::error(
            "homebrew",
            format!(
                "catalog_fetch_failed host={host} {}",
                format_error_chain(err)
            ),
        ),
    }
    result
}

/// Derive a safe local filename inside `roms_dir` from catalog metadata only
/// (never from the remote URL path).
pub fn safe_install_filename(entry: &HomebrewEntry) -> String {
    let mut stem = String::with_capacity(entry.title.len());
    let mut last_space = true;
    for ch in entry.title.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' {
            stem.push(ch);
            last_space = false;
        } else if ch == ' ' && !last_space {
            stem.push(' ');
            last_space = true;
        }
    }
    let stem = stem.trim().trim_matches('-');
    let base = if stem.is_empty() {
        entry.id.as_str()
    } else {
        stem
    };
    format!("{base}.{}", entry.format.extension())
}

fn disambiguated_filename(entry: &HomebrewEntry) -> String {
    let base = safe_install_filename(entry);
    let ext = entry.format.extension();
    let stem = base
        .strip_suffix(&format!(".{ext}"))
        .unwrap_or(entry.id.as_str());
    format!("{stem}-{}.{ext}", &entry.sha256[..8])
}

fn existing_matches(path: &Path, expected_rom_sha256: &str) -> bool {
    if !path.is_file() {
        return false;
    }
    fn64_rom_intake::fingerprint_rom_file(path, || false)
        .ok()
        .flatten()
        .is_some_and(|fp| fp.sha256 == expected_rom_sha256)
}

/// Remove any leftover `.fn64-homebrew-tmp-*` staging files left behind in
/// `roms_dir` by an earlier hard kill or power loss. Never touches real ROMs.
pub fn sweep_stale_staging_files(roms_dir: &Path) {
    let Ok(entries) = fs::read_dir(roms_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with(STAGING_PREFIX) {
            continue;
        }
        let path = entry.path();
        if path.is_file() {
            let _ = fs::remove_file(&path);
        }
    }
}

struct StreamSink<P> {
    roms_dir: PathBuf,
    temp: Option<NamedTempFile>,
    closed: bool,
    hasher: Sha256,
    received: u64,
    total_hint: u64,
    on_progress: P,
}

impl<P: FnMut(u64, u64)> StreamSink<P> {
    fn new(roms_dir: PathBuf, total_hint: u64, on_progress: P) -> Self {
        Self {
            roms_dir,
            temp: None,
            closed: false,
            hasher: Sha256::new(),
            received: 0,
            total_hint,
            on_progress,
        }
    }

    fn write_chunk(&mut self, chunk: &[u8], content_len: Option<usize>) -> io::Result<()> {
        // Close the race where the HTTP worker thread invokes `on_chunk` after
        // `install_entry` tore down the sink on cancel, timeout, or error:
        // checking `self.closed` before lazy temp-file creation guarantees no
        // fresh staging file can ever be created after teardown.
        if self.closed {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "staging sink closed",
            ));
        }
        if self.temp.is_none() {
            let file = tempfile::Builder::new()
                .prefix(STAGING_PREFIX)
                .tempfile_in(&self.roms_dir)?;
            self.temp = Some(file);
        }
        let file = self
            .temp
            .as_mut()
            .ok_or_else(|| io::Error::other("staging file closed"))?;
        file.write_all(chunk)?;
        self.hasher.update(chunk);
        self.received = self.received.saturating_add(chunk.len() as u64);
        let total = content_len
            .map(|len| len as u64)
            .unwrap_or(self.total_hint)
            .max(self.received);
        let received = self.received;
        (self.on_progress)(received, total);
        Ok(())
    }

    fn close_and_drop_temp(&mut self) {
        self.closed = true;
        drop(self.temp.take());
    }

    fn finish(&mut self) -> (Option<NamedTempFile>, u64, String) {
        self.closed = true;
        let temp = self.temp.take();
        let digest = fn64_net::hex(&self.hasher.clone().finalize());
        (temp, self.received, digest)
    }
}

const PERSIST_RETRY_DELAYS_MS: &[u64] = &[25, 50, 100, 200, 400];

/// Windows antivirus / search-indexer scans can briefly hold a freshly written
/// staging file without `FILE_SHARE_DELETE`, causing `SetFileAttributesW` /
/// `MoveFileExW` inside `persist_noclobber` to return `ERROR_SHARING_VIOLATION`
/// (32) or `ERROR_ACCESS_DENIED` (5 / `PermissionDenied`).
fn is_transient_persist_error(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::PermissionDenied {
        return true;
    }
    #[cfg(windows)]
    {
        matches!(err.raw_os_error(), Some(5 | 32))
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn persist_with_retry_attempts<T, F, S>(
    mut item: T,
    delays_ms: &[u64],
    mut attempt: F,
    mut sleep_ms: S,
) -> Result<(), (T, io::Error)>
where
    F: FnMut(T) -> Result<(), (T, io::Error)>,
    S: FnMut(u64),
{
    let mut attempt_idx = 0usize;
    loop {
        match attempt(item) {
            Ok(()) => return Ok(()),
            Err((returned, err)) => {
                if attempt_idx < delays_ms.len() && is_transient_persist_error(&err) {
                    sleep_ms(delays_ms[attempt_idx]);
                    attempt_idx += 1;
                    item = returned;
                    continue;
                }
                return Err((returned, err));
            }
        }
    }
}

fn persist_noclobber_with_retry(temp_path: TempPath, dest: &Path) -> Result<(), PathPersistError> {
    persist_with_retry_attempts(
        temp_path,
        PERSIST_RETRY_DELAYS_MS,
        |path| {
            path.persist_noclobber(dest)
                .map_err(|err| (err.path, err.error))
        },
        |ms| std::thread::sleep(Duration::from_millis(ms)),
    )
    .map_err(|(path, error)| PathPersistError { error, path })
}

/// Download `entry` over HTTPS, verify exact length and streaming SHA-256 into
/// a temporary file in `roms_dir`, validate `.z64`/`.zip` ROM integrity, and
/// atomically move it into `roms_dir` (zero partial files on any failure or cancel).
pub fn install_entry<P, V>(
    entry: &HomebrewEntry,
    roms_dir: &Path,
    download_policy: HttpPolicy<'_>,
    cancel: Arc<AtomicBool>,
    on_progress: P,
    on_verifying: V,
) -> Result<InstalledHomebrew, HomebrewError>
where
    P: FnMut(u64, u64) + Send + 'static,
    V: FnMut(),
{
    let host = crate::runtime_log::sanitize_relay_host(&entry.url);
    crate::runtime_log::info(
        "homebrew",
        format!(
            "install_start id={} bytes={} format={} host={host}",
            entry.id,
            entry.bytes,
            entry.format.as_str(),
        ),
    );
    let result = install_entry_inner(
        entry,
        roms_dir,
        download_policy,
        cancel,
        on_progress,
        on_verifying,
    );
    match &result {
        Ok(installed) => {
            let file_name = installed
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("unknown");
            let sha8 = &installed.rom_sha256[..8.min(installed.rom_sha256.len())];
            crate::runtime_log::info(
                "homebrew",
                format!(
                    "install_ok id={} bytes={} sha8={sha8} file={file_name}",
                    installed.id, installed.bytes
                ),
            );
        }
        Err(HomebrewError::Cancelled) => {
            crate::runtime_log::warn("homebrew", format!("install_cancelled id={}", entry.id));
        }
        Err(err) => {
            crate::runtime_log::error(
                "homebrew",
                format!(
                    "install_failed id={} bytes={} format={} host={host} {}",
                    entry.id,
                    entry.bytes,
                    entry.format.as_str(),
                    format_error_chain(err),
                ),
            );
        }
    }
    result
}

fn is_transient_download_error(err: &HttpGetError) -> bool {
    matches!(
        err,
        HttpGetError::Io(_) | HttpGetError::Timeout | HttpGetError::Status(500..=599)
    )
}

fn sleep_cancelable(duration: Duration, cancel: &AtomicBool) -> bool {
    let deadline = Instant::now() + duration;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        std::thread::sleep(remaining.min(Duration::from_millis(20)));
    }
    !cancel.load(Ordering::Relaxed)
}

fn install_entry_inner<P, V>(
    entry: &HomebrewEntry,
    roms_dir: &Path,
    download_policy: HttpPolicy<'_>,
    cancel: Arc<AtomicBool>,
    on_progress: P,
    on_verifying: V,
) -> Result<InstalledHomebrew, HomebrewError>
where
    P: FnMut(u64, u64) + Send + 'static,
    V: FnMut(),
{
    install_entry_inner_with_timeouts(
        entry,
        roms_dir,
        download_policy,
        cancel,
        on_progress,
        on_verifying,
        DOWNLOAD_TIMEOUT,
        DOWNLOAD_TOTAL_TIMEOUT,
        DOWNLOAD_RETRY_BACKOFF,
    )
}

#[allow(clippy::too_many_arguments)]
fn install_entry_inner_with_timeouts<P, V>(
    entry: &HomebrewEntry,
    roms_dir: &Path,
    download_policy: HttpPolicy<'_>,
    cancel: Arc<AtomicBool>,
    on_progress: P,
    mut on_verifying: V,
    attempt_timeout: Duration,
    total_timeout: Duration,
    retry_backoff: Duration,
) -> Result<InstalledHomebrew, HomebrewError>
where
    P: FnMut(u64, u64) + Send + 'static,
    V: FnMut(),
{
    if cancel.load(Ordering::Relaxed) {
        return Err(HomebrewError::Cancelled);
    }
    validate_url_with_policy(&entry.url, download_policy)?;
    if entry.bytes < 64 || entry.bytes > MAX_DOWNLOAD_BYTES as u64 {
        return Err(HomebrewError::InvalidCatalog(format!(
            "download size {} outside allowed bounds",
            entry.bytes
        )));
    }
    let expected_rom_sha = entry.expected_rom_sha256();
    let dest = roms_dir.join(safe_install_filename(entry));
    if existing_matches(&dest, expected_rom_sha) {
        return Ok(InstalledHomebrew {
            id: entry.id.clone(),
            title: entry.title.clone(),
            genre: entry.genre.clone(),
            path: std::path::absolute(&dest).unwrap_or(dest),
            rom_sha256: expected_rom_sha.to_owned(),
            bytes: entry.bytes,
        });
    }

    fs::create_dir_all(roms_dir)?;
    sweep_stale_staging_files(roms_dir);

    let host = crate::runtime_log::sanitize_relay_host(&entry.url);
    let max_bytes = (entry.bytes as usize).min(MAX_DOWNLOAD_BYTES);
    let shared_progress = Arc::new(Mutex::new(on_progress));
    let total_deadline = Instant::now() + total_timeout;

    let (temp, received, wire_digest) = {
        let mut completed = None;
        for attempt in 1..=DOWNLOAD_MAX_ATTEMPTS {
            if cancel.load(Ordering::Relaxed) {
                return Err(HomebrewError::Cancelled);
            }
            let Some(remaining) = total_deadline.checked_duration_since(Instant::now()) else {
                return Err(HomebrewError::Http(HttpGetError::Timeout));
            };
            let this_timeout = remaining.min(attempt_timeout);

            // Each attempt gets an isolated `StreamSink` so a late HTTP worker
            // thread from an earlier timed-out attempt cannot write into the
            // retry's staging file or corrupt its streaming SHA-256.
            let attempt_progress = Arc::clone(&shared_progress);
            let sink = Arc::new(Mutex::new(StreamSink::new(
                roms_dir.to_path_buf(),
                entry.bytes,
                move |got, total| {
                    let mut cb = attempt_progress
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    cb(got, total);
                },
            )));
            let sink_writer = Arc::clone(&sink);

            let stream_res = https_get_stream_with_policy(
                &entry.url,
                max_bytes,
                this_timeout,
                download_policy,
                Arc::clone(&cancel),
                move |chunk, content_len| {
                    let mut guard = sink_writer.lock().unwrap_or_else(|e| e.into_inner());
                    guard.write_chunk(chunk, content_len)
                },
            );

            match stream_res {
                Ok(_) => {
                    if cancel.load(Ordering::Relaxed) {
                        let mut guard = sink.lock().unwrap_or_else(|e| e.into_inner());
                        guard.close_and_drop_temp();
                        return Err(HomebrewError::Cancelled);
                    }
                    let mut guard = sink.lock().unwrap_or_else(|e| e.into_inner());
                    let (temp, received, digest) = guard.finish();
                    let Some(temp) = temp else {
                        return Err(HomebrewError::LengthMismatch {
                            expected: entry.bytes,
                            actual: received,
                        });
                    };
                    completed = Some((temp, received, digest));
                    break;
                }
                Err(err) => {
                    // Close the race where the HTTP worker thread returns `Finished(Err)`
                    // before unwinding `on_chunk`: mark closed and synchronously unlink
                    // any staging file so late chunks cannot recreate it and retries
                    // start from zero partial files.
                    {
                        let mut guard = sink.lock().unwrap_or_else(|e| e.into_inner());
                        guard.close_and_drop_temp();
                    }
                    if matches!(err, HttpGetError::Cancelled) || cancel.load(Ordering::Relaxed) {
                        return Err(HomebrewError::Cancelled);
                    }
                    if attempt < DOWNLOAD_MAX_ATTEMPTS && is_transient_download_error(&err) {
                        let Some(rem) = total_deadline.checked_duration_since(Instant::now())
                        else {
                            return Err(HomebrewError::Http(err));
                        };
                        let sleep_dur = retry_backoff.min(rem);
                        crate::runtime_log::warn(
                            "homebrew",
                            format!(
                                "install_retry id={} attempt={} max_attempts={} backoff_ms={} host={host} {}",
                                entry.id,
                                attempt + 1,
                                DOWNLOAD_MAX_ATTEMPTS,
                                sleep_dur.as_millis(),
                                format_error_chain(&HomebrewError::Http(err)),
                            ),
                        );
                        if !sleep_cancelable(sleep_dur, &cancel) {
                            return Err(HomebrewError::Cancelled);
                        }
                        continue;
                    }
                    return Err(HomebrewError::Http(err));
                }
            }
        }
        completed.expect("retry loop always breaks on success or returns on error")
    };

    if received != entry.bytes {
        return Err(HomebrewError::LengthMismatch {
            expected: entry.bytes,
            actual: received,
        });
    }
    if wire_digest != entry.sha256 {
        return Err(HomebrewError::DigestMismatch {
            expected: entry.sha256.clone(),
            actual: wire_digest,
        });
    }

    on_verifying();
    temp.as_file().sync_all()?;
    // Close our write handle before intake verification and rename so Windows
    // never holds an open write descriptor across `fingerprint_rom_file` or
    // `SetFileAttributesW`/`MoveFileExW` inside `persist_noclobber`. `TempPath`
    // still unlinks the staging file automatically on any error or cancel drop.
    let temp_path = temp.into_temp_path();

    let cancel_for_intake = Arc::clone(&cancel);
    let fingerprint = fn64_rom_intake::fingerprint_rom_file(&temp_path, move || {
        cancel_for_intake.load(Ordering::Relaxed)
    })?;
    let Some(fingerprint) = fingerprint else {
        return Err(HomebrewError::Cancelled);
    };
    if fingerprint.sha256 != expected_rom_sha {
        return Err(HomebrewError::RomDigestMismatch {
            expected: expected_rom_sha.to_owned(),
            actual: fingerprint.sha256,
        });
    }

    let final_path = match persist_noclobber_with_retry(temp_path, &dest) {
        Ok(()) => dest,
        Err(persist_err) if persist_err.error.kind() == io::ErrorKind::AlreadyExists => {
            if existing_matches(&dest, expected_rom_sha) {
                dest
            } else {
                let alt = roms_dir.join(disambiguated_filename(entry));
                if existing_matches(&alt, expected_rom_sha) {
                    alt
                } else {
                    persist_noclobber_with_retry(persist_err.path, &alt)
                        .map_err(|e| HomebrewError::Io(e.error))?;
                    alt
                }
            }
        }
        Err(persist_err) => return Err(HomebrewError::Io(persist_err.error)),
    };

    Ok(InstalledHomebrew {
        id: entry.id.clone(),
        title: entry.title.clone(),
        genre: entry.genre.clone(),
        path: std::path::absolute(&final_path).unwrap_or(final_path),
        rom_sha256: fingerprint.sha256,
        bytes: entry.bytes,
    })
}

/// Profile-shared cache directory for SHA-256-verified homebrew cover PNGs:
/// `<cache_dir>/homebrew-covers/`.
pub fn homebrew_covers_cache_dir(paths: &crate::profile_paths::ProfilePaths) -> PathBuf {
    paths.roms_dir().with_file_name("cache").join("homebrew-covers")
}

/// Content-addressed disk cache path `<cache_dir>/<cover_sha256>.png`.
/// Returns `None` if `cover_sha256` is not a valid lowercase 64-hex digest.
pub fn homebrew_cover_cache_path(cache_dir: &Path, cover_sha256: &str) -> Option<PathBuf> {
    is_lowercase_sha256(cover_sha256).then(|| cache_dir.join(format!("{cover_sha256}.png")))
}

/// Remove leftover `.fn64-homebrew-cover-tmp-*` staging files in `cache_dir`
/// whose modification time is older than [`COVER_STAGING_STALE_AGE`] (10 min).
///
/// Interleaving closed: up to 4 concurrent cover workers plus the install
/// thread (and sibling `fn64` processes sharing the household cache) create
/// staging files in `cache_dir` concurrently. Gating deletion on `mtime` age
/// prevents one worker from unlinking another worker's in-flight temp file.
pub fn sweep_stale_cover_staging_files(cache_dir: &Path) {
    sweep_stale_cover_staging_files_older_than(
        cache_dir,
        COVER_STAGING_STALE_AGE,
        SystemTime::now(),
    );
}

fn sweep_stale_cover_staging_files_older_than(
    cache_dir: &Path,
    max_age: Duration,
    now: SystemTime,
) {
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with(COVER_STAGING_PREFIX) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        let Ok(age) = now.duration_since(modified) else {
            continue;
        };
        if age > max_age {
            let _ = fs::remove_file(&path);
        }
    }
}

fn read_bounded_cover_file(path: &Path, max_bytes: usize) -> io::Result<Option<Vec<u8>>> {
    let file = fs::File::open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > max_bytes as u64 {
        return Ok(None);
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(max_bytes as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Ok(None);
    }
    Ok(Some(bytes))
}

fn verify_and_decode_cached_cover(
    path: &Path,
    expected_sha256: &str,
    max_bytes: usize,
) -> Option<crate::game_identity::LocalCoverImage> {
    let bytes = read_bounded_cover_file(path, max_bytes).ok().flatten()?;
    let actual = fn64_net::hex(&Sha256::digest(&bytes));
    if actual != expected_sha256 {
        return None;
    }
    crate::box_art::load_cover_image(path).ok()
}

/// Offline-only load of a previously verified cached homebrew cover PNG from
/// `<cache_dir>/<cover_sha256>.png`. Never performs network I/O and re-checks
/// size and SHA-256 before decoding.
pub fn load_cached_cover(
    cache_dir: &Path,
    cover_sha256: &str,
) -> Option<crate::game_identity::LocalCoverImage> {
    let path = homebrew_cover_cache_path(cache_dir, cover_sha256)?;
    if !path.is_file() {
        return None;
    }
    verify_and_decode_cached_cover(&path, cover_sha256, MAX_COVER_BYTES)
}

/// Load a verified homebrew cover from disk cache or fetch it over HTTPS with
/// strict policy enforcement, 2 MiB size cap, SHA-256 verification, strict PNG
/// decode via `box_art::load_cover_image`, and atomic temp-file persistence.
pub fn fetch_or_load_cover(
    cache_dir: &Path,
    cover_url: &str,
    cover_sha256: &str,
    cover_policy: HttpPolicy<'_>,
    cancel: Arc<AtomicBool>,
) -> Result<crate::game_identity::LocalCoverImage, HomebrewError> {
    fetch_or_load_cover_with_limit(
        cache_dir,
        cover_url,
        cover_sha256,
        cover_policy,
        MAX_COVER_BYTES,
        cancel,
    )
}

fn fetch_or_load_cover_with_limit(
    cache_dir: &Path,
    cover_url: &str,
    cover_sha256: &str,
    cover_policy: HttpPolicy<'_>,
    max_bytes: usize,
    cancel: Arc<AtomicBool>,
) -> Result<crate::game_identity::LocalCoverImage, HomebrewError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(HomebrewError::Cancelled);
    }
    if !is_lowercase_sha256(cover_sha256) {
        return Err(HomebrewError::InvalidCatalog(
            "invalid cover_sha256".to_owned(),
        ));
    }
    validate_url_with_policy(cover_url, cover_policy)?;
    let dest = homebrew_cover_cache_path(cache_dir, cover_sha256).ok_or_else(|| {
        HomebrewError::InvalidCatalog("invalid cover_sha256".to_owned())
    })?;
    if dest.is_file() {
        if let Some(image) = verify_and_decode_cached_cover(&dest, cover_sha256, max_bytes) {
            return Ok(image);
        }
        let _ = fs::remove_file(&dest);
    }

    let bytes = https_get_with_policy(
        cover_url,
        max_bytes,
        COVER_TIMEOUT,
        cover_policy,
        Arc::clone(&cancel),
    )
    .map_err(|err| match err {
        HttpGetError::Cancelled => HomebrewError::Cancelled,
        other => HomebrewError::Http(other),
    })?;
    if cancel.load(Ordering::Relaxed) {
        return Err(HomebrewError::Cancelled);
    }
    if bytes.len() > max_bytes {
        return Err(HomebrewError::Http(HttpGetError::TooLarge(max_bytes)));
    }
    let actual_sha = fn64_net::hex(&Sha256::digest(&bytes));
    if actual_sha != cover_sha256 {
        return Err(HomebrewError::DigestMismatch {
            expected: cover_sha256.to_owned(),
            actual: actual_sha,
        });
    }

    fs::create_dir_all(cache_dir)?;

    let mut temp = tempfile::Builder::new()
        .prefix(COVER_STAGING_PREFIX)
        .suffix(".png")
        .tempfile_in(cache_dir)?;
    temp.write_all(&bytes)?;
    temp.as_file().sync_all()?;
    // Close write handle before decode and persist for Windows compatibility.
    let temp_path = temp.into_temp_path();

    let image = crate::box_art::load_cover_image(&temp_path)?;
    if cancel.load(Ordering::Relaxed) {
        return Err(HomebrewError::Cancelled);
    }
    match persist_noclobber_with_retry(temp_path, &dest) {
        Ok(()) => {}
        Err(persist_err) if persist_err.error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(persist_err) => {
            let sha8 = &cover_sha256[..8.min(cover_sha256.len())];
            crate::runtime_log::warn(
                "homebrew",
                format!(
                    "cover_cache_persist_failed sha8={sha8} err={}",
                    persist_err.error
                ),
            );
        }
    }
    Ok(image)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    fn synthetic_z64(seed: u8, size: usize) -> Vec<u8> {
        let mut rom = vec![seed; size.max(4096)];
        rom[0..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        rom[0x20..0x34].fill(b' ');
        rom[0x20..0x29].copy_from_slice(b"HOMEBREW ");
        rom
    }

    fn synthetic_stored_zip(member_name: &str, payload: &[u8]) -> Vec<u8> {
        let crc = fn64_rom_intake::zip_crc32(payload);
        let name = member_name.as_bytes();
        let mut out = Vec::new();
        // Local file header.
        out.extend_from_slice(&0x04034b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // Stored
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(payload);

        let cd_offset = out.len() as u32;
        // Central directory header.
        out.extend_from_slice(&0x02014b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // local header offset 0
        out.extend_from_slice(name);

        let cd_size = out.len() as u32 - cd_offset;
        // End of central directory.
        out.extend_from_slice(&0x06054b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        fn64_net::hex(&Sha256::digest(bytes))
    }

    fn local_policy() -> HttpPolicy<'static> {
        HttpPolicy {
            allowed_hosts: &["127.0.0.1"],
            max_redirects: 2,
            allow_loopback_http: true,
            require_standard_https_port: false,
        }
    }

    fn spawn_mock_server(
        responses: Vec<Vec<u8>>,
    ) -> (u16, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                loop {
                    line.clear();
                    let n = reader.read_line(&mut line).unwrap();
                    if n == 0 || line == "\r\n" || line == "\n" {
                        break;
                    }
                }
                let _ = stream.write_all(&response);
                let _ = stream.flush();
            }
        });
        (port, handle)
    }

    fn http_200(body: &[u8]) -> Vec<u8> {
        let mut resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        resp.extend_from_slice(body);
        resp
    }

    fn catalog_json_for(port: u16, entry_json: &str) -> Vec<u8> {
        format!(r#"{{"version":1,"entries":[{entry_json}]}}"#)
            .replace("{PORT}", &port.to_string())
            .into_bytes()
    }

    #[test]
    fn mock_http_z64_and_zip_install_verify_sha256_and_write_atomically() {
        let z64 = synthetic_z64(0x11, 8192);
        let z64_sha = sha256_hex(&z64);

        let zip_inner = synthetic_z64(0x22, 8192);
        let zip_inner_sha = sha256_hex(&zip_inner);
        let zip_bytes = synthetic_stored_zip("Game.z64", &zip_inner);
        let zip_sha = sha256_hex(&zip_bytes);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let catalog_body = format!(
            r#"{{
              "version": 1,
              "entries": [
                {{
                  "id": "demo-kart",
                  "title": "Demo Kart",
                  "author": "alice",
                  "genre": "Racing",
                  "summary": "Fast kart demo.",
                  "license": "MIT",
                  "license_url": "http://127.0.0.1:{port}/license",
                  "source_url": "http://127.0.0.1:{port}/source",
                  "url": "http://127.0.0.1:{port}/demo-kart.z64",
                  "bytes": {},
                  "sha256": "{z64_sha}",
                  "format": "z64",
                  "enabled": true
                }},
                {{
                  "id": "demo-zip",
                  "title": "Demo Zip Puzzle",
                  "author": "bob",
                  "genre": "Puzzle",
                  "license": "Unlicense",
                  "license_url": "http://127.0.0.1:{port}/license",
                  "source_url": "http://127.0.0.1:{port}/source",
                  "url": "http://127.0.0.1:{port}/demo-zip.zip",
                  "bytes": {},
                  "sha256": "{zip_sha}",
                  "rom_sha256": "{zip_inner_sha}",
                  "format": "zip",
                  "enabled": true
                }}
              ]
            }}"#,
            z64.len(),
            zip_bytes.len()
        )
        .into_bytes();

        let z64_clone = z64.clone();
        let zip_clone = zip_bytes.clone();
        let server = thread::spawn(move || {
            for body in [catalog_body, z64_clone, zip_clone] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                    line.clear();
                }
                let _ = stream.write_all(&http_200(&body));
            }
        });

        let entries = fetch_catalog(
            &format!("http://127.0.0.1:{port}/index.json"),
            local_policy(),
            local_policy(),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(entries.len(), 2);

        let dir = tempfile::tempdir().unwrap();
        let roms_dir = dir.path().join("roms");

        let progress_seen = Arc::new(AtomicBool::new(false));
        let progress_flag = Arc::clone(&progress_seen);
        let mut verifying_seen = false;
        let installed_z64 = install_entry(
            &entries[0],
            &roms_dir,
            local_policy(),
            Arc::new(AtomicBool::new(false)),
            move |got, total| {
                assert!(got <= total);
                if got > 0 {
                    progress_flag.store(true, Ordering::Relaxed);
                }
            },
            || verifying_seen = true,
        )
        .unwrap();
        assert!(progress_seen.load(Ordering::Relaxed));
        assert!(verifying_seen);
        assert_eq!(installed_z64.rom_sha256, z64_sha);
        assert_eq!(installed_z64.path.file_name().unwrap(), "Demo Kart.z64");
        assert_eq!(
            fn64_rom_intake::ingest_rom_file(&installed_z64.path)
                .unwrap()
                .sha256,
            z64_sha
        );

        let installed_zip = install_entry(
            &entries[1],
            &roms_dir,
            local_policy(),
            Arc::new(AtomicBool::new(false)),
            |_, _| {},
            || {},
        )
        .unwrap();
        assert_eq!(installed_zip.rom_sha256, zip_inner_sha);
        assert_eq!(
            installed_zip.path.file_name().unwrap(),
            "Demo Zip Puzzle.zip"
        );
        assert_eq!(
            fn64_rom_intake::ingest_rom_file(&installed_zip.path)
                .unwrap()
                .sha256,
            zip_inner_sha
        );

        // Recording both newly installed games immediately surfaces them on the shelf
        // with canonical SHA-256 populated (including the single-game .zip!).
        let paths = crate::profile_paths::ProfilePaths::resolve(Some(dir.path()));
        crate::rom_shelf::record_indexed_rom(&paths, &installed_z64.path, &installed_z64.rom_sha256)
            .unwrap();
        crate::rom_shelf::record_indexed_rom(&paths, &installed_zip.path, &installed_zip.rom_sha256)
            .unwrap();
        let shelf = crate::rom_shelf::discover(&paths);
        assert_eq!(shelf.len(), 2);
        assert!(shelf
            .iter()
            .any(|r| r.title == "Demo Kart" && r.canonical_sha256.as_deref() == Some(z64_sha.as_str())));
        assert!(shelf
            .iter()
            .any(|r| r.title == "Demo Zip Puzzle" && r.canonical_sha256.as_deref() == Some(zip_inner_sha.as_str())));

        server.join().unwrap();
    }

    #[test]
    fn sha256_mismatch_rejects_and_leaves_zero_bytes_in_roms_dir() {
        let mut payload = synthetic_z64(0x33, 4096);
        let expected_sha = sha256_hex(&payload);
        // Flip one byte in transit.
        payload[100] ^= 0xFF;

        let (port, server) = spawn_mock_server(vec![http_200(&payload)]);
        let entry = HomebrewEntry {
            id: "tampered".into(),
            title: "Tampered Game".into(),
            author: "dev".into(),
            genre: "Action".into(),
            summary: None,
            license: "MIT".into(),
            license_url: format!("http://127.0.0.1:{port}/license"),
            source_url: format!("http://127.0.0.1:{port}/source"),
            url: format!("http://127.0.0.1:{port}/tampered.z64"),
            bytes: payload.len() as u64,
            sha256: expected_sha,
            rom_sha256: None,
            format: HomebrewFormat::Z64,
            enabled: true,
            cover_url: None,
            cover_sha256: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let roms_dir = dir.path().join("roms");
        let err = install_entry(
            &entry,
            &roms_dir,
            local_policy(),
            Arc::new(AtomicBool::new(false)),
            |_, _| {},
            || {},
        )
        .unwrap_err();
        server.join().unwrap();

        assert!(
            matches!(err, HomebrewError::DigestMismatch { .. }),
            "expected DigestMismatch, got {err:?}"
        );
        let remaining: Vec<_> = fs::read_dir(&roms_dir).unwrap().collect();
        assert!(remaining.is_empty(), "expected 0 files in roms_dir");
    }

    #[test]
    fn oversized_body_is_rejected_with_zero_files_written() {
        let oversized = synthetic_z64(0x44, 8192);
        let (port, server) = spawn_mock_server(vec![http_200(&oversized)]);
        let entry = HomebrewEntry {
            id: "too-big".into(),
            title: "Too Big".into(),
            author: "dev".into(),
            genre: "Action".into(),
            summary: None,
            license: "MIT".into(),
            license_url: format!("http://127.0.0.1:{port}/license"),
            source_url: format!("http://127.0.0.1:{port}/source"),
            url: format!("http://127.0.0.1:{port}/big.z64"),
            bytes: 4096, // server sends 8192 bytes (> declared 4096)
            sha256: "a".repeat(64),
            rom_sha256: None,
            format: HomebrewFormat::Z64,
            enabled: true,
            cover_url: None,
            cover_sha256: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let roms_dir = dir.path().join("roms");
        let err = install_entry(
            &entry,
            &roms_dir,
            local_policy(),
            Arc::new(AtomicBool::new(false)),
            |_, _| {},
            || {},
        )
        .unwrap_err();
        server.join().unwrap();

        assert!(
            matches!(err, HomebrewError::Http(HttpGetError::TooLarge(4096))),
            "expected TooLarge(4096), got {err:?}"
        );
        let remaining: Vec<_> = fs::read_dir(&roms_dir).unwrap().collect();
        assert!(remaining.is_empty(), "expected 0 files in roms_dir");
    }

    #[test]
    fn non_https_and_disallowed_redirect_hosts_are_blocked() {
        let rom = synthetic_z64(0x55, 4096);
        let sha = sha256_hex(&rom);
        // 1. Production policy rejects plain HTTP and unlisted hosts during catalog parse.
        let bad_http = catalog_json_for(
            80,
            &format!(
                r#"{{"id":"bad","title":"Bad","author":"dev","genre":"Puzzle","license":"MIT","license_url":"https://github.com/a/b","source_url":"https://github.com/a/b","url":"http://github.com/a/b.z64","bytes":4096,"sha256":"{sha}","format":"z64","enabled":true}}"#
            ),
        );
        assert!(matches!(
            parse_catalog(&bad_http, production_download_policy()),
            Err(HomebrewError::Http(HttpGetError::InvalidUrl))
        ));

        let bad_host = catalog_json_for(
            443,
            &format!(
                r#"{{"id":"bad","title":"Bad","author":"dev","genre":"Puzzle","license":"MIT","license_url":"https://github.com/a/b","source_url":"https://github.com/a/b","url":"https://evil.example/rom.z64","bytes":4096,"sha256":"{sha}","format":"z64","enabled":true}}"#
            ),
        );
        assert!(matches!(
            parse_catalog(&bad_host, production_download_policy()),
            Err(HomebrewError::Http(HttpGetError::DisallowedHost))
        ));

        // 2. Runtime redirect to an unlisted host is blocked before connecting.
        let redirect =
            b"HTTP/1.1 302 Found\r\nLocation: https://evil.example/payload.z64\r\n\r\n".to_vec();
        let (port, server) = spawn_mock_server(vec![redirect]);
        let entry = HomebrewEntry {
            id: "redir".into(),
            title: "Redirect Test".into(),
            author: "dev".into(),
            genre: "Puzzle".into(),
            summary: None,
            license: "MIT".into(),
            license_url: format!("http://127.0.0.1:{port}/license"),
            source_url: format!("http://127.0.0.1:{port}/source"),
            url: format!("http://127.0.0.1:{port}/start.z64"),
            bytes: 4096,
            sha256: sha,
            rom_sha256: None,
            format: HomebrewFormat::Z64,
            enabled: true,
            cover_url: None,
            cover_sha256: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let roms_dir = dir.path().join("roms");
        let err = install_entry(
            &entry,
            &roms_dir,
            local_policy(),
            Arc::new(AtomicBool::new(false)),
            |_, _| {},
            || {},
        )
        .unwrap_err();
        server.join().unwrap();
        assert!(
            matches!(err, HomebrewError::Http(HttpGetError::DisallowedHost)),
            "expected DisallowedHost, got {err:?}"
        );
        assert!(fs::read_dir(&roms_dir).unwrap().next().is_none());
    }

    #[test]
    fn mid_download_cancel_aborts_cleanly_with_zero_files_written() {
        let rom = synthetic_z64(0x66, 8192);
        let sha = sha256_hex(&rom);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (sent_tx, sent_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let rom_len = rom.len();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                line.clear();
            }
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {rom_len}\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&rom[..512]);
            let _ = stream.flush();
            let _ = sent_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(3));
        });

        let entry = HomebrewEntry {
            id: "cancel-me".into(),
            title: "Cancel Me".into(),
            author: "dev".into(),
            genre: "Puzzle".into(),
            summary: None,
            license: "MIT".into(),
            license_url: format!("http://127.0.0.1:{port}/license"),
            source_url: format!("http://127.0.0.1:{port}/source"),
            url: format!("http://127.0.0.1:{port}/cancel.z64"),
            bytes: rom_len as u64,
            sha256: sha,
            rom_sha256: None,
            format: HomebrewFormat::Z64,
            enabled: true,
            cover_url: None,
            cover_sha256: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let roms_dir = dir.path().join("roms");
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_trigger = Arc::clone(&cancel);
        let err = install_entry(
            &entry,
            &roms_dir,
            local_policy(),
            cancel,
            move |_got, _total| {
                let _ = sent_rx.recv_timeout(Duration::from_secs(3));
                cancel_trigger.store(true, Ordering::Relaxed);
            },
            || {},
        )
        .unwrap_err();
        let _ = release_tx.send(());
        server.join().unwrap();

        assert!(
            matches!(err, HomebrewError::Cancelled),
            "expected Cancelled, got {err:?}"
        );
        assert!(
            fs::read_dir(&roms_dir).unwrap().next().is_none(),
            "cancelled install must leave 0 bytes in roms_dir"
        );
    }

    #[test]
    fn http_error_and_offline_connection_refused_report_clean_errors() {
        let (port, server) = spawn_mock_server(vec![
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n".to_vec(),
        ]);
        let err = fetch_catalog(
            &format!("http://127.0.0.1:{port}/index.json"),
            local_policy(),
            local_policy(),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap_err();
        server.join().unwrap();
        assert!(matches!(err, HomebrewError::Http(HttpGetError::Status(503))));

        // Offline: bind then immediately drop listener so port refuses connection.
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_port = closed.local_addr().unwrap().port();
        drop(closed);
        let err = fetch_catalog(
            &format!("http://127.0.0.1:{dead_port}/index.json"),
            local_policy(),
            local_policy(),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap_err();
        assert!(matches!(err, HomebrewError::Http(HttpGetError::Io(_))));
    }

    #[test]
    fn stream_sink_refuses_writes_after_close_without_recreating_staging_file() {
        let dir = tempfile::tempdir().unwrap();
        let roms_dir = dir.path().join("roms");
        fs::create_dir_all(&roms_dir).unwrap();

        // 1. Write a chunk (creates staging file with STAGING_PREFIX), close & drop,
        //    then simulate a late HTTP worker chunk arriving after teardown.
        let mut sink = StreamSink::new(roms_dir.clone(), 4096, |_, _| {});
        sink.write_chunk(b"first-chunk", Some(4096)).unwrap();
        let staged: Vec<_> = fs::read_dir(&roms_dir)
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert_eq!(staged.len(), 1);
        assert!(staged[0]
            .file_name()
            .to_string_lossy()
            .starts_with(STAGING_PREFIX));

        sink.close_and_drop_temp();
        assert!(
            fs::read_dir(&roms_dir).unwrap().next().is_none(),
            "close_and_drop_temp must immediately unlink staging file"
        );

        let late_err = sink.write_chunk(b"late-chunk", Some(4096)).unwrap_err();
        assert_eq!(late_err.kind(), io::ErrorKind::BrokenPipe);
        assert!(
            fs::read_dir(&roms_dir).unwrap().next().is_none(),
            "late chunk after close must never recreate a staging file"
        );

        // 2. Also guard close-before-first-chunk (lazy creation never fires).
        let mut empty_sink = StreamSink::new(roms_dir.clone(), 4096, |_, _| {});
        empty_sink.close_and_drop_temp();
        let late_err = empty_sink.write_chunk(b"late-chunk", Some(4096)).unwrap_err();
        assert_eq!(late_err.kind(), io::ErrorKind::BrokenPipe);
        assert!(fs::read_dir(&roms_dir).unwrap().next().is_none());
    }

    #[test]
    fn stale_staging_prefix_files_are_swept_without_touching_roms() {
        let dir = tempfile::tempdir().unwrap();
        let roms_dir = dir.path().join("roms");
        fs::create_dir_all(&roms_dir).unwrap();

        let stale_a = roms_dir.join(format!("{STAGING_PREFIX}abc123"));
        let stale_b = roms_dir.join(format!("{STAGING_PREFIX}xyz999"));
        let keep_rom = roms_dir.join("Real Game.z64");
        let keep_hidden = roms_dir.join(".unrelated-dotfile");
        fs::write(&stale_a, b"partial-a").unwrap();
        fs::write(&stale_b, b"partial-b").unwrap();
        fs::write(&keep_rom, b"real-rom").unwrap();
        fs::write(&keep_hidden, b"keep-me").unwrap();

        sweep_stale_staging_files(&roms_dir);

        assert!(!stale_a.exists());
        assert!(!stale_b.exists());
        assert!(keep_rom.is_file());
        assert!(keep_hidden.is_file());
    }

    #[test]
    fn persist_retry_recovers_from_transient_windows_sharing_violation() {
        let mut sleeps = Vec::new();
        let mut tries = 0usize;
        let res = persist_with_retry_attempts(
            "staging",
            &[25, 50, 100],
            |item| {
                tries += 1;
                if tries < 3 {
                    Err((
                        item,
                        io::Error::new(io::ErrorKind::PermissionDenied, "sharing violation"),
                    ))
                } else {
                    Ok(())
                }
            },
            |ms| sleeps.push(ms),
        );
        assert!(res.is_ok());
        assert_eq!(tries, 3);
        assert_eq!(sleeps, vec![25, 50]);

        // AlreadyExists must NOT be retried (immediate noclobber fallback).
        let mut exists_sleeps = Vec::new();
        let mut exists_tries = 0usize;
        let err = persist_with_retry_attempts(
            "staging",
            &[25, 50],
            |item| {
                exists_tries += 1;
                Err((item, io::Error::new(io::ErrorKind::AlreadyExists, "exists")))
            },
            |ms| exists_sleeps.push(ms),
        )
        .unwrap_err();
        assert_eq!(err.1.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(exists_tries, 1);
        assert!(exists_sleeps.is_empty());

        // Exhausting retries propagates the final error and returns the item.
        let mut exhaust_sleeps = Vec::new();
        let err = persist_with_retry_attempts(
            "staging",
            &[10, 20],
            |item| {
                Err((
                    item,
                    io::Error::new(io::ErrorKind::PermissionDenied, "still locked"),
                ))
            },
            |ms| exhaust_sleeps.push(ms),
        )
        .unwrap_err();
        assert_eq!(err.0, "staging");
        assert_eq!(err.1.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(exhaust_sleeps, vec![10, 20]);

        // On Unix, raw errno 5 (EIO) and 32 (EPIPE) must NOT be retried as Windows sharing errors.
        #[cfg(not(windows))]
        {
            assert!(!is_transient_persist_error(&io::Error::from_raw_os_error(5)));
            assert!(!is_transient_persist_error(&io::Error::from_raw_os_error(32)));
        }
    }

    #[test]
    fn install_closes_staging_handle_before_persist_and_disambiguates_on_conflict() {
        let rom = synthetic_z64(0x77, 4096);
        let sha = sha256_hex(&rom);
        let (port, server) = spawn_mock_server(vec![http_200(&rom)]);
        let entry = HomebrewEntry {
            id: "conflict-demo".into(),
            title: "Conflict Demo".into(),
            author: "dev".into(),
            genre: "Action".into(),
            summary: None,
            license: "MIT".into(),
            license_url: format!("http://127.0.0.1:{port}/license"),
            source_url: format!("http://127.0.0.1:{port}/source"),
            url: format!("http://127.0.0.1:{port}/conflict.z64"),
            bytes: rom.len() as u64,
            sha256: sha.clone(),
            rom_sha256: None,
            format: HomebrewFormat::Z64,
            enabled: true,
            cover_url: None,
            cover_sha256: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let roms_dir = dir.path().join("roms");
        fs::create_dir_all(&roms_dir).unwrap();
        // Pre-populate destination with different bytes to force disambiguation via alt path.
        let existing = roms_dir.join("Conflict Demo.z64");
        fs::write(&existing, synthetic_z64(0x88, 4096)).unwrap();

        let installed = install_entry(
            &entry,
            &roms_dir,
            local_policy(),
            Arc::new(AtomicBool::new(false)),
            |_, _| {},
            || {},
        )
        .unwrap();
        server.join().unwrap();

        let expected_alt = format!("Conflict Demo-{}.z64", &sha[..8]);
        assert_eq!(installed.path.file_name().unwrap(), expected_alt.as_str());
        assert!(existing.is_file());
        // Zero staging files left behind.
        let staging_left: Vec<_> = fs::read_dir(&roms_dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with(STAGING_PREFIX))
            .collect();
        assert!(staging_left.is_empty());
    }

    #[test]
    fn homebrew_error_chain_logs_exact_failure_details_into_runtime_log() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::profile_paths::ProfilePaths::resolve(Some(dir.path()));
        crate::runtime_log::init(&paths);

        let (port, server) = spawn_mock_server(vec![
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n".to_vec(),
            http_200(&synthetic_z64(0x99, 4096)),
        ]);

        let cat_err = fetch_catalog(
            &format!("http://127.0.0.1:{port}/index.json"),
            local_policy(),
            local_policy(),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap_err();
        assert!(matches!(cat_err, HomebrewError::Http(HttpGetError::Status(503))));

        let bad_entry = HomebrewEntry {
            id: "broken-digest".into(),
            title: "Broken Digest".into(),
            author: "dev".into(),
            genre: "Action".into(),
            summary: None,
            license: "MIT".into(),
            license_url: format!("http://127.0.0.1:{port}/license"),
            source_url: format!("http://127.0.0.1:{port}/source"),
            url: format!("http://127.0.0.1:{port}/rom.z64"),
            bytes: 4096,
            sha256: "0".repeat(64),
            rom_sha256: None,
            format: HomebrewFormat::Z64,
            enabled: true,
            cover_url: None,
            cover_sha256: None,
        };
        let roms_dir = dir.path().join("roms");
        let inst_err = install_entry(
            &bad_entry,
            &roms_dir,
            local_policy(),
            Arc::new(AtomicBool::new(false)),
            |_, _| {},
            || {},
        )
        .unwrap_err();
        server.join().unwrap();
        assert!(matches!(inst_err, HomebrewError::DigestMismatch { .. }));

        let log = fs::read_to_string(crate::runtime_log::log_path(&paths)).unwrap();
        assert!(
            log.contains("[ERROR] [homebrew] catalog_fetch_failed")
                && log.contains("kind=http")
                && log.contains("HTTP status 503"),
            "expected catalog_fetch_failed with HTTP status 503 in log:\n{log}"
        );
        assert!(
            log.contains("[INFO] [homebrew] install_start id=broken-digest bytes=4096 format=z64"),
            "expected install_start in log:\n{log}"
        );
        assert!(
            log.contains("[ERROR] [homebrew] install_failed id=broken-digest")
                && log.contains("kind=digest_mismatch")
                && log.contains("SHA-256 verification failed"),
            "expected install_failed with digest_mismatch chain in log:\n{log}"
        );
    }

    fn synthetic_cover_png(width: u32, height: u32, rgba_seed: [u8; 4]) -> Vec<u8> {
        let pixels = rgba_seed.repeat((width * height) as usize);
        fn64_render_wgpu::texture_pack::encode_rgba8_png(width, height, &pixels).unwrap()
    }

    #[test]
    fn catalog_parsing_supports_optional_covers_and_fails_closed_on_unverified_metadata() {
        let rom_sha = |ch: char| ch.to_string().repeat(64);
        let cover_sha = "1".repeat(64);
        let raw = format!(
            r#"{{
                "version": 1,
                "entries": [
                    {{
                        "id": "no-cover",
                        "title": "No Cover",
                        "author": "dev",
                        "genre": "Puzzle",
                        "license": "MIT",
                        "license_url": "https://github.com/a/b",
                        "source_url": "https://github.com/a/b",
                        "url": "https://github.com/a/b/releases/download/v1/a.z64",
                        "bytes": 4096,
                        "sha256": "{s1}",
                        "format": "z64",
                        "enabled": true
                    }},
                    {{
                        "id": "valid-cover",
                        "title": "Valid Cover",
                        "author": "dev",
                        "genre": "Racing",
                        "license": "MIT",
                        "license_url": "https://github.com/a/b",
                        "source_url": "https://github.com/a/b",
                        "url": "https://github.com/a/b/releases/download/v1/b.z64",
                        "bytes": 4096,
                        "sha256": "{s2}",
                        "format": "z64",
                        "enabled": true,
                        "cover_url": "https://fn64.app/homebrew/covers/valid-cover.png",
                        "cover_sha256": "{cover_sha}"
                    }},
                    {{
                        "id": "missing-sha",
                        "title": "Missing Sha",
                        "author": "dev",
                        "genre": "Action",
                        "license": "MIT",
                        "license_url": "https://github.com/a/b",
                        "source_url": "https://github.com/a/b",
                        "url": "https://github.com/a/b/releases/download/v1/c.z64",
                        "bytes": 4096,
                        "sha256": "{s3}",
                        "format": "z64",
                        "enabled": true,
                        "cover_url": "https://fn64.app/homebrew/covers/missing-sha.png"
                    }},
                    {{
                        "id": "bad-sha",
                        "title": "Bad Sha",
                        "author": "dev",
                        "genre": "Action",
                        "license": "MIT",
                        "license_url": "https://github.com/a/b",
                        "source_url": "https://github.com/a/b",
                        "url": "https://github.com/a/b/releases/download/v1/d.z64",
                        "bytes": 4096,
                        "sha256": "{s4}",
                        "format": "z64",
                        "enabled": true,
                        "cover_url": "https://fn64.app/homebrew/covers/bad-sha.png",
                        "cover_sha256": "NOT-A-VALID-SHA"
                    }},
                    {{
                        "id": "http-cover",
                        "title": "Http Cover",
                        "author": "dev",
                        "genre": "Action",
                        "license": "MIT",
                        "license_url": "https://github.com/a/b",
                        "source_url": "https://github.com/a/b",
                        "url": "https://github.com/a/b/releases/download/v1/e.z64",
                        "bytes": 4096,
                        "sha256": "{s5}",
                        "format": "z64",
                        "enabled": true,
                        "cover_url": "http://fn64.app/homebrew/covers/http-cover.png",
                        "cover_sha256": "{cover_sha}"
                    }},
                    {{
                        "id": "foreign-host-cover",
                        "title": "Foreign Host",
                        "author": "dev",
                        "genre": "Action",
                        "license": "MIT",
                        "license_url": "https://github.com/a/b",
                        "source_url": "https://github.com/a/b",
                        "url": "https://github.com/a/b/releases/download/v1/f.z64",
                        "bytes": 4096,
                        "sha256": "{s6}",
                        "format": "z64",
                        "enabled": true,
                        "cover_url": "https://evil.example/cover.png",
                        "cover_sha256": "{cover_sha}"
                    }}
                ]
            }}"#,
            s1 = rom_sha('a'),
            s2 = rom_sha('b'),
            s3 = rom_sha('c'),
            s4 = rom_sha('d'),
            s5 = rom_sha('e'),
            s6 = rom_sha('f'),
        );

        let entries = parse_catalog(raw.as_bytes(), production_download_policy()).unwrap();
        assert_eq!(entries.len(), 6);
        assert_eq!(entries[0].validated_cover(), None);
        assert_eq!(
            entries[1].validated_cover(),
            Some((
                "https://fn64.app/homebrew/covers/valid-cover.png",
                cover_sha.as_str()
            ))
        );
        // Unverified / invalid covers are stripped (fail closed) while keeping the game entry.
        for ignored in &entries[2..] {
            assert_eq!(ignored.cover_url, None, "expected None for {}", ignored.id);
            assert_eq!(ignored.cover_sha256, None, "expected None for {}", ignored.id);
            assert_eq!(ignored.validated_cover(), None);
        }
    }

    #[test]
    fn cover_fetch_verifies_sha256_persists_atomically_and_serves_disk_cache_without_network() {
        let png = synthetic_cover_png(20, 14, [42, 160, 220, 255]);
        let sha = sha256_hex(&png);
        let (port, server) = spawn_mock_server(vec![http_200(&png)]);

        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("homebrew-covers");
        let url = format!("http://127.0.0.1:{port}/cover.png");

        let img = fetch_or_load_cover(
            &cache_dir,
            &url,
            &sha,
            local_policy(),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        server.join().unwrap();

        assert_eq!((img.width, img.height), (20, 14));
        let cached_file = homebrew_cover_cache_path(&cache_dir, &sha).unwrap();
        assert!(cached_file.is_file());
        // Zero staging files left behind.
        let staging: Vec<_> = fs::read_dir(&cache_dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(COVER_STAGING_PREFIX)
            })
            .collect();
        assert!(staging.is_empty());

        // Second load with dead port must hit disk cache with zero network requests.
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_port = closed.local_addr().unwrap().port();
        drop(closed);
        let cached_img = fetch_or_load_cover(
            &cache_dir,
            &format!("http://127.0.0.1:{dead_port}/unreachable.png"),
            &sha,
            local_policy(),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(cached_img.id, img.id);
        assert_eq!((cached_img.width, cached_img.height), (20, 14));

        // Offline helper loads the exact same cover without a URL.
        let offline = load_cached_cover(&cache_dir, &sha).expect("offline cache hit");
        assert_eq!(offline.id, img.id);
    }

    #[test]
    fn cover_fetch_rejects_sha256_mismatch_size_cap_and_corrupt_png_with_zero_cached_files() {
        let png = synthetic_cover_png(16, 12, [200, 80, 40, 255]);
        let wrong_sha = "f".repeat(64);
        let bad_png = b"not-a-valid-png-payload".to_vec();
        let bad_png_sha = sha256_hex(&bad_png);
        let oversized = vec![0xABu8; 4096];
        let oversized_sha = sha256_hex(&oversized);

        let (port, server) = spawn_mock_server(vec![
            http_200(&png),
            http_200(&oversized),
            http_200(&bad_png),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("homebrew-covers");

        // 1. SHA-256 mismatch rejected.
        let err = fetch_or_load_cover(
            &cache_dir,
            &format!("http://127.0.0.1:{port}/mismatch.png"),
            &wrong_sha,
            local_policy(),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap_err();
        assert!(matches!(err, HomebrewError::DigestMismatch { .. }));

        // 2. Size cap exceeded rejected.
        let err = fetch_or_load_cover_with_limit(
            &cache_dir,
            &format!("http://127.0.0.1:{port}/oversized.png"),
            &oversized_sha,
            local_policy(),
            1024,
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap_err();
        assert!(matches!(err, HomebrewError::Http(HttpGetError::TooLarge(1024))));

        // 3. Matching SHA-256 but corrupt PNG rejected and temp unlinked.
        let err = fetch_or_load_cover(
            &cache_dir,
            &format!("http://127.0.0.1:{port}/corrupt.png"),
            &bad_png_sha,
            local_policy(),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap_err();
        assert!(matches!(err, HomebrewError::Cover(_)));
        server.join().unwrap();

        let files: Vec<_> = fs::read_dir(&cache_dir)
            .map(|rd| rd.filter_map(Result::ok).collect())
            .unwrap_or_default();
        assert!(files.is_empty(), "rejected covers must leave 0 cached files: {files:?}");
    }

    #[test]
    fn cover_fetch_honors_pre_cancelled_token_without_touching_network() {
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_port = closed.local_addr().unwrap().port();
        drop(closed);
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("homebrew-covers");
        let err = fetch_or_load_cover(
            &cache_dir,
            &format!("http://127.0.0.1:{dead_port}/cover.png"),
            &"a".repeat(64),
            local_policy(),
            Arc::new(AtomicBool::new(true)),
        )
        .unwrap_err();
        assert!(matches!(err, HomebrewError::Cancelled));
        assert!(!cache_dir.exists());
    }

    #[test]
    fn cover_fetch_preserves_fresh_inflight_staging_file_and_sweeps_only_stale_files() {
        let png = synthetic_cover_png(20, 14, [60, 180, 120, 255]);
        let sha = sha256_hex(&png);
        let (port, server) = spawn_mock_server(vec![http_200(&png)]);

        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("homebrew-covers");
        fs::create_dir_all(&cache_dir).unwrap();

        // Simulate a concurrent worker holding a fresh in-flight staging file.
        let inflight = cache_dir.join(format!("{COVER_STAGING_PREFIX}inflight.png"));
        fs::write(&inflight, b"partial-inflight-cover").unwrap();

        let img = fetch_or_load_cover(
            &cache_dir,
            &format!("http://127.0.0.1:{port}/other-cover.png"),
            &sha,
            local_policy(),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        server.join().unwrap();
        assert_eq!((img.width, img.height), (20, 14));
        assert!(
            inflight.is_file(),
            "fetch_or_load_cover must never unlink a fresh concurrent staging file"
        );

        // Age-gated sweep keeps fresh staging files and real covers, and removes >10 min stale staging files.
        let stale = cache_dir.join(format!("{COVER_STAGING_PREFIX}stale.png"));
        {
            let f = fs::File::create(&stale).unwrap();
            f.set_modified(SystemTime::now() - COVER_STAGING_STALE_AGE - Duration::from_secs(60))
                .unwrap();
        }
        let cached_cover = homebrew_cover_cache_path(&cache_dir, &sha).unwrap();
        {
            let f = fs::OpenOptions::new().write(true).open(&cached_cover).unwrap();
            f.set_modified(SystemTime::now() - COVER_STAGING_STALE_AGE - Duration::from_secs(60))
                .unwrap();
        }

        sweep_stale_cover_staging_files(&cache_dir);

        assert!(!stale.exists(), "staging file older than 10 min must be swept");
        assert!(inflight.is_file(), "fresh in-flight staging file must remain intact");
        assert!(cached_cover.is_file(), "real cached cover must never be swept");
    }

    #[test]
    fn catalog_parsing_ignores_future_additive_unknown_fields() {
        let sha = "a".repeat(64);
        let cover_sha = "b".repeat(64);
        let raw = format!(
            r#"{{
                "version": 1,
                "generated_at": "2027-01-01T00:00:00Z",
                "future_catalog_flag": true,
                "entries": [{{
                    "id": "future-game",
                    "title": "Future Game",
                    "author": "dev",
                    "genre": "Action",
                    "license": "MIT",
                    "license_url": "https://github.com/a/b",
                    "source_url": "https://github.com/a/b",
                    "url": "https://github.com/a/b/releases/download/v1/game.z64",
                    "bytes": 4096,
                    "sha256": "{sha}",
                    "format": "z64",
                    "enabled": true,
                    "cover_url": "https://fn64.app/homebrew/covers/future-game.png",
                    "cover_sha256": "{cover_sha}",
                    "future_entry_field": {{"nested": [1, 2, 3]}}
                }}]
            }}"#
        );
        let entries = parse_catalog(raw.as_bytes(), production_download_policy()).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "future-game");
        assert_eq!(
            entries[0].validated_cover(),
            Some((
                "https://fn64.app/homebrew/covers/future-game.png",
                cover_sha.as_str()
            ))
        );
    }

    #[test]
    fn install_retries_once_on_transient_io_and_5xx_and_verifies_sha256() {
        use std::sync::atomic::AtomicUsize;

        let dir = tempfile::tempdir().unwrap();
        let paths = crate::profile_paths::ProfilePaths::resolve(Some(dir.path()));
        crate::runtime_log::init(&paths);

        // 1. Attempt 1 truncates mid-body (HttpGetError::Io(UnexpectedEof)) after
        //    staging partial bytes; attempt 2 succeeds with exact SHA-256.
        let rom_io = synthetic_z64(0xA1, 8192);
        let sha_io = sha256_hex(&rom_io);
        let truncated_resp = {
            let mut resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                rom_io.len()
            )
            .into_bytes();
            resp.extend_from_slice(&rom_io[..1024]);
            resp
        };
        let (port_io, server_io) = spawn_mock_server(vec![truncated_resp, http_200(&rom_io)]);
        let entry_io = HomebrewEntry {
            id: "retry-io".into(),
            title: "Retry Io".into(),
            author: "dev".into(),
            genre: "Racing".into(),
            summary: None,
            license: "MIT".into(),
            license_url: format!("http://127.0.0.1:{port_io}/license"),
            source_url: format!("http://127.0.0.1:{port_io}/source"),
            url: format!("http://127.0.0.1:{port_io}/retry-io.z64"),
            bytes: rom_io.len() as u64,
            sha256: sha_io.clone(),
            rom_sha256: None,
            format: HomebrewFormat::Z64,
            enabled: true,
            cover_url: None,
            cover_sha256: None,
        };
        let roms_dir = dir.path().join("roms");
        let installed_io = install_entry_inner_with_timeouts(
            &entry_io,
            &roms_dir,
            local_policy(),
            Arc::new(AtomicBool::new(false)),
            |_, _| {},
            || {},
            Duration::from_secs(5),
            Duration::from_secs(10),
            Duration::from_millis(10),
        )
        .unwrap();
        server_io.join().unwrap();
        assert_eq!(installed_io.rom_sha256, sha_io);
        assert_eq!(
            fn64_rom_intake::ingest_rom_file(&installed_io.path)
                .unwrap()
                .sha256,
            sha_io
        );

        // 2. Attempt 1 returns HTTP 503; attempt 2 succeeds with exact SHA-256.
        let rom_503 = synthetic_z64(0xB2, 8192);
        let sha_503 = sha256_hex(&rom_503);
        let (port_503, server_503) = spawn_mock_server(vec![
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec(),
            http_200(&rom_503),
        ]);
        let entry_503 = HomebrewEntry {
            id: "retry-503".into(),
            title: "Retry 503".into(),
            author: "dev".into(),
            genre: "Puzzle".into(),
            summary: None,
            license: "MIT".into(),
            license_url: format!("http://127.0.0.1:{port_503}/license"),
            source_url: format!("http://127.0.0.1:{port_503}/source"),
            url: format!("http://127.0.0.1:{port_503}/retry-503.z64"),
            bytes: rom_503.len() as u64,
            sha256: sha_503.clone(),
            rom_sha256: None,
            format: HomebrewFormat::Z64,
            enabled: true,
            cover_url: None,
            cover_sha256: None,
        };
        let installed_503 = install_entry_inner_with_timeouts(
            &entry_503,
            &roms_dir,
            local_policy(),
            Arc::new(AtomicBool::new(false)),
            |_, _| {},
            || {},
            Duration::from_secs(5),
            Duration::from_secs(10),
            Duration::from_millis(10),
        )
        .unwrap();
        server_503.join().unwrap();
        assert_eq!(installed_503.rom_sha256, sha_503);

        // Zero leftover staging files after both retried installs.
        let staging_left: Vec<_> = fs::read_dir(&roms_dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with(STAGING_PREFIX))
            .collect();
        assert!(staging_left.is_empty());

        // Verify `install_retry` was logged cleanly to fn64.log.
        let log = fs::read_to_string(crate::runtime_log::log_path(&paths)).unwrap();
        assert!(
            log.contains("[WARN] [homebrew] install_retry id=retry-io attempt=2 max_attempts=2"),
            "expected install_retry for retry-io in log:\n{log}"
        );
        assert!(
            log.contains("[WARN] [homebrew] install_retry id=retry-503 attempt=2 max_attempts=2")
                && log.contains("HTTP status 503"),
            "expected install_retry for retry-503 in log:\n{log}"
        );

        // 3. Permanent HTTP 404 must NEVER retry (exactly 1 request observed).
        let listener_404 = TcpListener::bind("127.0.0.1:0").unwrap();
        let port_404 = listener_404.local_addr().unwrap().port();
        listener_404.set_nonblocking(false).unwrap();
        let hits_404 = Arc::new(AtomicUsize::new(0));
        let hits_404_srv = Arc::clone(&hits_404);
        let (done_404_tx, done_404_rx) = mpsc::channel::<()>();
        let server_404 = thread::spawn(move || {
            listener_404.set_nonblocking(true).unwrap();
            loop {
                match listener_404.accept() {
                    Ok((mut stream, _)) => {
                        hits_404_srv.fetch_add(1, Ordering::Relaxed);
                        stream
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        let mut reader = BufReader::new(&stream);
                        let mut line = String::new();
                        while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                            line.clear();
                        }
                        let _ = stream.write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        if done_404_rx.try_recv().is_ok() {
                            break;
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        let entry_404 = HomebrewEntry {
            id: "no-retry-404".into(),
            title: "No Retry 404".into(),
            author: "dev".into(),
            genre: "Puzzle".into(),
            summary: None,
            license: "MIT".into(),
            license_url: format!("http://127.0.0.1:{port_404}/license"),
            source_url: format!("http://127.0.0.1:{port_404}/source"),
            url: format!("http://127.0.0.1:{port_404}/missing.z64"),
            bytes: 4096,
            sha256: "c".repeat(64),
            rom_sha256: None,
            format: HomebrewFormat::Z64,
            enabled: true,
            cover_url: None,
            cover_sha256: None,
        };
        let err_404 = install_entry_inner_with_timeouts(
            &entry_404,
            &roms_dir,
            local_policy(),
            Arc::new(AtomicBool::new(false)),
            |_, _| {},
            || {},
            Duration::from_secs(5),
            Duration::from_secs(10),
            Duration::from_millis(10),
        )
        .unwrap_err();
        let _ = done_404_tx.send(());
        server_404.join().unwrap();
        assert!(
            matches!(err_404, HomebrewError::Http(HttpGetError::Status(404))),
            "expected Status(404), got {err_404:?}"
        );
        assert_eq!(hits_404.load(Ordering::Relaxed), 1, "404 must never retry");

        // 4. Cancelled install during retry backoff must NOT retry and must return Cancelled.
        let listener_cancel = TcpListener::bind("127.0.0.1:0").unwrap();
        let port_cancel = listener_cancel.local_addr().unwrap().port();
        let hits_cancel = Arc::new(AtomicUsize::new(0));
        let hits_cancel_srv = Arc::clone(&hits_cancel);
        let cancel_token = Arc::new(AtomicBool::new(false));
        let cancel_after_first = Arc::clone(&cancel_token);
        let (done_cancel_tx, done_cancel_rx) = mpsc::channel::<()>();
        let server_cancel = thread::spawn(move || {
            listener_cancel.set_nonblocking(true).unwrap();
            loop {
                match listener_cancel.accept() {
                    Ok((mut stream, _)) => {
                        hits_cancel_srv.fetch_add(1, Ordering::Relaxed);
                        stream
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        let mut reader = BufReader::new(&stream);
                        let mut line = String::new();
                        while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                            line.clear();
                        }
                        let _ = stream.write_all(
                            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                        // Trigger cancel immediately after attempt 1 fails with transient 503.
                        cancel_after_first.store(true, Ordering::Relaxed);
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        if done_cancel_rx.try_recv().is_ok() {
                            break;
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        let entry_cancel = HomebrewEntry {
            id: "no-retry-cancel".into(),
            title: "No Retry Cancel".into(),
            author: "dev".into(),
            genre: "Puzzle".into(),
            summary: None,
            license: "MIT".into(),
            license_url: format!("http://127.0.0.1:{port_cancel}/license"),
            source_url: format!("http://127.0.0.1:{port_cancel}/source"),
            url: format!("http://127.0.0.1:{port_cancel}/cancel.z64"),
            bytes: 4096,
            sha256: "d".repeat(64),
            rom_sha256: None,
            format: HomebrewFormat::Z64,
            enabled: true,
            cover_url: None,
            cover_sha256: None,
        };
        let err_cancel = install_entry_inner_with_timeouts(
            &entry_cancel,
            &roms_dir,
            local_policy(),
            cancel_token,
            |_, _| {},
            || {},
            Duration::from_secs(5),
            Duration::from_secs(10),
            Duration::from_millis(250),
        )
        .unwrap_err();
        let _ = done_cancel_tx.send(());
        server_cancel.join().unwrap();
        assert!(
            matches!(err_cancel, HomebrewError::Cancelled),
            "expected Cancelled, got {err_cancel:?}"
        );
        assert_eq!(
            hits_cancel.load(Ordering::Relaxed),
            1,
            "cancelled install must never retry"
        );
    }
}
