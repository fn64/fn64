//! Cover paths and boot image publication shared by linked and runtime games.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use fn64_render_wgpu::texture_pack::{encode_rgba8_png, TexturePackError};
use tempfile::NamedTempFile;

use crate::profile_paths::ProfilePaths;

#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
mod shelf;
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
pub(crate) use shelf::{catalog_sha1, CatalogSha1};
#[cfg(all(test, fn64_runtime_rom, not(fn64_game_linked)))]
pub(crate) use shelf::RomArtKey;
#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
pub use shelf::{
    clear_custom_cover, import_custom_cover, library_worker, load_cached_manifest,
    load_cover_image, BoxArtSettings, CoverScan,
};

#[derive(Debug, thiserror::Error)]
pub enum BoxArtError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Intake(#[from] fn64_rom_intake::RomIntakeError),
    #[error(transparent)]
    Http(#[from] fn64_net::HttpGetError),
    #[error(transparent)]
    Png(#[from] TexturePackError),
    #[error("invalid art manifest: {0}")]
    Json(#[from] serde_json::Error),
    #[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
    #[error("expected an art manifest v1 with valid ROM identifiers")]
    InvalidManifest,
    #[error("expected a lowercase SHA-256 digest")]
    InvalidDigest,
    #[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
    #[error("file exceeds {0} bytes")]
    TooLarge(usize),
    #[cfg(all(
        target_os = "macos",
        any(test, all(fn64_runtime_rom, not(fn64_game_linked)))
    ))]
    #[error("cannot convert the selected cover to PNG")]
    Conversion,
    #[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
    #[error("cover worker stopped")]
    WorkerStopped,
}

fn cache_dir(paths: &ProfilePaths) -> PathBuf {
    paths.roms_dir().with_file_name("cache")
}

struct CoverPaths {
    custom: PathBuf,
    cached: PathBuf,
}

impl CoverPaths {
    fn new(paths: &ProfilePaths, sha256: &str) -> Result<Self, BoxArtError> {
        if fn64_net::parse_hex::<32>(sha256).is_none()
            || sha256.bytes().any(|b| b.is_ascii_uppercase())
        {
            return Err(BoxArtError::InvalidDigest);
        }
        let file = format!("{sha256}.png");
        Ok(Self {
            custom: paths.roms_dir().with_file_name("covers").join(&file),
            cached: cache_dir(paths).join("covers").join(file),
        })
    }

    fn local(&self, rom: &Path) -> Option<PathBuf> {
        if self.custom.is_file() {
            return Some(self.custom.clone());
        }
        sidecar(rom).or_else(|| self.cached.is_file().then(|| self.cached.clone()))
    }
}

fn sidecar(rom: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    let extensions = ["png", "jpg", "jpeg", "webp", "heic"];
    #[cfg(not(target_os = "macos"))]
    let extensions = ["png"];
    extensions
        .into_iter()
        .map(|ext| rom.with_extension(ext))
        .find(|path| path.is_file())
}

fn staged_file(path: &Path, bytes: &[u8]) -> Result<NamedTempFile, BoxArtError> {
    let dir = path.parent().expect("profile file has a parent");
    fs::create_dir_all(dir)?;
    let mut temp = NamedTempFile::new_in(dir)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    Ok(temp)
}

pub fn take_boot_request(
    pending: &mut Option<PathBuf>,
    has_picture: bool,
    rgba: &[u8],
) -> Option<PathBuf> {
    pending.take_if(|_| has_picture && !crate::framebuffer::is_flat(rgba))
}

/// The hash-only boot route can identify sidecars through the canonical ROM and
/// the shelf index. For an unindexed external ROM, pass its path explicitly.
#[cfg(test)]
pub fn save_boot_title_fallback(
    paths: &ProfilePaths,
    sha256: &str,
    rgba_pixels: &[u8],
    width: u32,
    height: u32,
) -> Result<bool, BoxArtError> {
    let rom = paths.roms_dir().join(format!("{sha256}.z64"));
    save_boot_title_fallback_for_rom(paths, sha256, &rom, rgba_pixels, width, height)
}

pub fn save_boot_title_fallback_for_rom(
    paths: &ProfilePaths,
    sha256: &str,
    rom: &Path,
    rgba_pixels: &[u8],
    width: u32,
    height: u32,
) -> Result<bool, BoxArtError> {
    let files = CoverPaths::new(paths, sha256)?;
    if files.local(rom).is_some() {
        return Ok(false);
    }
    #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
    {
        let index = crate::rom_shelf::load_index(paths);
        if index.custom_covers.get(sha256).is_some_and(|p| p.is_file())
            || index
                .entries
                .iter()
                .any(|(path, item)| item.sha256 == sha256 && sidecar(path).is_some())
        {
            return Ok(false);
        }
    }
    let png = encode_rgba8_png(width, height, rgba_pixels)?;
    let temp = staged_file(&files.cached, &png)?;
    if files.custom.try_exists()? || sidecar(rom).is_some() {
        return Ok(false);
    }
    publish_title(temp, &files.cached)
}

fn publish_title(temp: NamedTempFile, cached: &Path) -> Result<bool, BoxArtError> {
    // A fetch can finish between the initial cache check and the completed
    // PNG encode. Only the fetch may replace an existing file.
    match temp.persist_noclobber(cached) {
        Ok(_) => Ok(true),
        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e.error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_non_flat_picture_consumes_boot_request_once() {
        let mut pending = Some(PathBuf::from("image.z64"));
        let picture = [0, 0, 0, 255, 0, 1, 0, 255];
        assert_eq!(take_boot_request(&mut pending, false, &picture), None);
        assert_eq!(take_boot_request(&mut pending, true, &[0, 0, 0, 255]), None);
        assert_eq!(
            take_boot_request(&mut pending, true, &picture),
            Some(PathBuf::from("image.z64"))
        );
        assert_eq!(take_boot_request(&mut pending, true, &picture), None);
    }
}
