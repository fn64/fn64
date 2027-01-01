//! Local F1 folder polling. Only validated, immutable images cross the commit boundary.

use std::collections::BTreeMap;
use std::time::SystemTime;

use super::*;

type Files = BTreeMap<PathBuf, (SystemTime, u64)>;
const MAX_FILES: usize = 4096;
const MAX_DECODED_BYTES: usize = 512 * 1024 * 1024;

/// Poll from a worker, never from a draw. One watcher follows one local folder.
pub struct TexturePackWatcher {
    dir: PathBuf,
    last: Option<(u64, Files)>,
    failed: Option<(u64, Files)>,
    warning: Option<String>,
}

fn rejected(summary: impl Into<String>) -> TexturePackError {
    TexturePackError::ValidationRejected {
        count: 1,
        summary: summary.into(),
    }
}

impl TexturePackWatcher {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            last: None,
            failed: None,
            warning: None,
        }
    }

    /// Run until the session ends or switches folders. The sleeping worker
    /// holds no strong reference to the renderer or its background loaders.
    pub(super) fn spawn(pack: &TexturePackControl, dir: PathBuf) -> std::io::Result<()> {
        let weak = Arc::downgrade(&pack.0);
        let epoch = pack.0.watch_epoch.load(Ordering::Acquire);
        thread::Builder::new()
            .name("fn64-texture-watcher".into())
            .spawn(move || {
                let mut watcher = Self::new(dir);
                while let Some(inner) = weak.upgrade() {
                    let control = TexturePackControl(inner);
                    let generation = control.overrides_generation();
                    if control.0.watch_epoch.load(Ordering::Acquire) != epoch
                        || control.stats().override_dir.as_ref() != Some(&watcher.dir)
                    {
                        break;
                    }
                    let _ = watcher.poll_generation(&control, generation);
                    drop(control);
                    thread::sleep(Duration::from_millis(500));
                }
            })?;
        Ok(())
    }

    fn files(&self) -> Result<Files, TexturePackError> {
        let io = |source| TexturePackError::Io {
            path: self.dir.clone(),
            source,
        };
        let mut files = Files::new();
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(files),
            Err(err) => return Err(io(err)),
        };
        for item in entries {
            let path = item.map_err(io)?.path();
            if !path
                .extension()
                .and_then(|s| s.to_str())
                .is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("png") || ext.eq_ignore_ascii_case("ktx2")
                })
                || path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .and_then(|s| s.parse::<TextureHash>().ok())
                    .is_none()
            {
                continue;
            }
            let meta = fs::symlink_metadata(&path).map_err(io)?;
            if !meta.is_file() {
                return Err(rejected(format!(
                    "{} is not a regular file",
                    path.display()
                )));
            }
            files.insert(path, (meta.modified().map_err(io)?, meta.len()));
            if files.len() > MAX_FILES {
                return Err(rejected("watched pack exceeds 4096 files"));
            }
        }
        Ok(files)
    }

    /// Returns true only after a successful swap. Editors may temporarily
    /// unlink the old file before renaming a new one into place.
    pub fn poll(&mut self, pack: &TexturePackControl) -> Result<bool, TexturePackError> {
        self.poll_generation(pack, pack.overrides_generation())
    }

    fn poll_generation(
        &mut self,
        pack: &TexturePackControl,
        generation: u64,
    ) -> Result<bool, TexturePackError> {
        let result = self.try_reload(pack, generation);
        if let Err(error) = &result {
            let message = error.to_string();
            if self.warning.as_ref() != Some(&message) {
                eprintln!(
                    "[fn64-render-wgpu] WARNING: texture reload failed for {}: {message}. Keeping the previous generation.",
                    self.dir.display()
                );
                self.warning = Some(message);
            }
        } else if self.failed.is_none() {
            self.warning = None;
        }
        result
    }

    fn try_reload(
        &mut self,
        pack: &TexturePackControl,
        generation: u64,
    ) -> Result<bool, TexturePackError> {
        if pack.hot_replacement_pinned() {
            return Err(TexturePackError::HotReplacementPinned);
        }
        if !pack.overrides_enabled() || pack.stats().override_dir.as_ref() != Some(&self.dir) {
            return Ok(false);
        }
        let files = self.files()?;
        // A corrupt save should cost one decode, even if the editor is left
        // open overnight. A changed size, timestamp or generation retries it.
        if self
            .failed
            .as_ref()
            .is_some_and(|(g, bad)| *g == generation && *bad == files)
        {
            return Ok(false);
        }
        self.failed = None;
        let previous = self.last.as_ref().filter(|(g, _)| *g == generation);
        if previous.is_some_and(|(_, old)| old == &files) {
            return Ok(false);
        }
        if files.is_empty() && pack.indexed_override_count() == 0 {
            self.last = Some((generation, files));
            return Ok(false);
        }
        let result = self
            .stage(pack, previous.map(|(_, old)| old), &files)
            .and_then(|staged| {
                if self.files()? != files {
                    return Err(rejected("texture files changed during validation"));
                }
                pack.commit_staged_if_generation(staged, generation, None)
            });
        if let Err(error) = result {
            if matches!(error, TexturePackError::ValidationRejected { .. }) {
                self.failed = Some((generation, files));
            }
            return Err(error);
        }
        self.last = Some((generation.wrapping_add(1), files));
        let callback = pack
            .0
            .on_override_ready
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(callback) = callback {
            callback();
        }
        Ok(true)
    }

    fn stage(
        &self,
        pack: &TexturePackControl,
        previous: Option<&Files>,
        files: &Files,
    ) -> Result<StagedTexturePack, TexturePackError> {
        let mut staged = TexturePackIndex::stage_dir_metadata(&self.dir, None, false)?;
        if !staged.has_blocking_errors() {
            let active = {
                let guard = pack
                    .0
                    .index_state
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.index.clone()
            };
            if active
                .entries
                .keys()
                .any(|hash| !staged.index.contains(hash))
            {
                return Err(rejected(
                    "missing active texture, use explicit reload to remove entries",
                ));
            }
            let mut remaining = MAX_DECODED_BYTES;
            for matched in &mut staged.report.matched {
                let hash = matched.hash;
                let entry = staged.index.entries.get_mut(&hash).expect("staged winner");
                let path = &entry.path;
                let cached = previous
                    .filter(|old| old.get(path) == files.get(path))
                    .and_then(|_| active.get(&hash))
                    .filter(|old| old.path == *path)
                    .and_then(|old| Some((old.expected_sha256?, active.ready.get(&hash)?.clone())));
                let (digest, image) = match cached {
                    Some(pair) => pair,
                    None => {
                        let bytes = read_bounded_regular_file(path, MAX_OVERRIDE_FILE_BYTES)?;
                        let result = match entry.format {
                            TextureOverrideFormat::Png => decode_png_strict(&bytes)
                                .map(TextureOverrideImage::from_decoded_with_mipmaps),
                            TextureOverrideFormat::Ktx2 => decode_ktx2(&bytes),
                            TextureOverrideFormat::Dds => decode_dds(&bytes),
                        };
                        let image =
                            result.map_err(|err| rejected(format!("{}: {err}", path.display())))?;
                        (sha256_bytes(&bytes), image)
                    }
                };
                remaining = remaining
                    .checked_sub(image.mip_levels().iter().map(Vec::len).sum())
                    .ok_or_else(|| rejected("watched pack exceeds 512 MiB decoded"))?;
                matched.file_sha256 = Some(digest);
                matched.width = image.width();
                matched.height = image.height();
                matched.mip_levels = image.mip_level_count();
                entry.expected_sha256 = Some(digest);
                staged.index.ready.insert(hash, image);
            }
        }
        Ok(staged)
    }
}
