//! Worker-side RT64 export. The session observation multimap is the authority
//! for collisions, including originals observed while the PNG queue was full.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::Component;

use super::*;

const MAX_ROWS: usize = 4096;
const MAX_PNG_BYTES: usize = 256 * 1024 * 1024;
const MANIFEST: &str = "rt64-associations.json";

#[cfg(target_os = "macos")]
fn is_os_managed_prefix_symlink(path: &Path, meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    if meta.uid() != 0 {
        return false;
    }
    let expected_canonical = if path == Path::new("/tmp") {
        Path::new("/private/tmp")
    } else if path == Path::new("/var") {
        Path::new("/private/var")
    } else if path == Path::new("/etc") {
        Path::new("/private/etc")
    } else {
        return false;
    };
    matches!(fs::canonicalize(path), Ok(canon) if canon == expected_canonical)
        && fs::metadata(path).is_ok_and(|target| target.is_dir())
}

#[cfg(not(target_os = "macos"))]
fn is_os_managed_prefix_symlink(_path: &Path, _meta: &fs::Metadata) -> bool {
    false
}

fn ensure_directory(dir: &Path) -> io::Result<()> {
    if dir.as_os_str().is_empty() {
        return Err(io::Error::other("empty dump path"));
    }
    if dir.components().any(|part| part == Component::ParentDir) {
        return Err(io::Error::other(
            "parent traversal in texture dump directory",
        ));
    }
    let components: Vec<Component<'_>> = dir.components().collect();
    let mut path = PathBuf::new();
    for (index, part) in components.iter().enumerate() {
        path.push(part);
        // On Windows, a bare volume or share prefix (`\\?\C:`, `C:`, `\\server\share`)
        // without its following `RootDir` addresses the raw device or per-drive CWD;
        // `symlink_metadata("\\?\C:")` fails with `ERROR_INVALID_FUNCTION`. Combine
        // `Prefix + RootDir` before probing.
        if matches!(part, Component::Prefix(_))
            && matches!(components.get(index + 1), Some(Component::RootDir))
        {
            continue;
        }
        let has_descendant = components[index + 1..]
            .iter()
            .any(|next| matches!(next, Component::Normal(_)));
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => {}
            Ok(meta)
                if has_descendant
                    && meta.file_type().is_symlink()
                    && is_os_managed_prefix_symlink(&path, &meta) => {}
            Ok(_) => {
                return Err(io::Error::other(format!(
                    "unsafe dump directory component {}",
                    path.display()
                )))
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => fs::create_dir(&path)?,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn regular_or_missing(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(io::Error::other(format!(
            "unsafe dump target {}",
            path.display()
        ))),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

fn publish(path: &Path, data: &[u8], replace: bool) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let temp = path.with_file_name(format!(
        ".fn64-{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = File::create_new(&temp)?;
    let result = (|| {
        file.write_all(data)?;
        file.flush()?;
        drop(file);
        if replace {
            regular_or_missing(path)?;
            fs::rename(&temp, path)
        } else {
            // Publish without replacing an artist's existing file.
            fs::hard_link(&temp, path)
        }
    })();
    if !replace || result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    id: Option<u64>,
    format: u32,
    width: u32,
    height: u32,
    // Without an admitted ID two unrelated originals may have the same shape.
    unidentified: Option<TextureHash>,
}

struct Row {
    original: ObservedOriginalTile,
    bit_depth: u32,
    tlut: Option<u64>,
    ambiguous: bool,
    saved: bool,
}

pub(super) struct Associations {
    dir: PathBuf,
    store: Arc<TileObservationStore>,
    rows: BTreeMap<Key, Row>,
    written: HashMap<u64, ObservedOriginalTile>,
    remaining: usize,
    limit: usize,
    dirty: bool,
    revision: u64,
}

impl Associations {
    pub(super) fn new(dir: &Path, store: Arc<TileObservationStore>) -> io::Result<Self> {
        ensure_directory(dir)?;
        regular_or_missing(&dir.join(MANIFEST))?;
        Ok(Self {
            dir: dir.to_owned(),
            store,
            rows: BTreeMap::new(),
            written: HashMap::new(),
            remaining: MAX_PNG_BYTES,
            limit: MAX_ROWS,
            dirty: false,
            revision: 0,
        })
    }

    pub(super) fn record(
        &mut self,
        tmem: &TmemGpuProjection,
        tile: TileBindingParams,
        decoded: &DecodedTexture,
        metrics: &DumperMetrics,
    ) -> io::Result<()> {
        let original = ObservedOriginalTile::from_decoded(decoded);
        let admitted = compute_admitted_rt64_v5_hash(tmem, tile)
            .ok()
            .filter(|h| (h.geometry.width, h.geometry.height) == (original.width, original.height));
        let id = admitted.map(|h| h.hash);
        let key = Key {
            id,
            format: tile.format,
            width: original.width,
            height: original.height,
            unidentified: id.is_none().then_some(original.key),
        };
        if let Some(row) = self.rows.get_mut(&key) {
            if row.original != original && !row.ambiguous {
                row.ambiguous = true;
                self.dirty = true;
            }
            return Ok(());
        }
        if self.rows.len() >= self.limit {
            return Ok(());
        }
        self.dirty = true;
        let row = self.rows.entry(key).or_insert(Row {
            original,
            bit_depth: 4 << tile.pixel_size,
            tlut: admitted.and_then(|h| h.tlut_hash),
            ambiguous: false,
            saved: false,
        });
        let Some(id) = id else { return Ok(()) };
        if let Some(first) = self.written.get(&id) {
            row.ambiguous = *first != original;
            row.saved = !row.ambiguous;
            return Ok(());
        }
        ensure_directory(&self.dir)?;
        let target = self.dir.join(format!("{id:016x}.png"));
        if regular_or_missing(&target)? {
            let existing = read_bounded_regular_file(&target, MAX_OVERRIDE_FILE_BYTES)
                .and_then(|bytes| decode_png_strict(&bytes))
                .map_err(io::Error::other)?;
            if existing != *decoded {
                row.ambiguous = true;
                return Err(io::Error::other(format!(
                    "different pixels already exist at {}",
                    target.display()
                )));
            }
            metrics
                .skipped_existing_count
                .fetch_add(1, Ordering::Relaxed);
        } else {
            let png = encode_rgba8_png(original.width, original.height, decoded.rgba8())
                .map_err(io::Error::other)?;
            self.remaining = self
                .remaining
                .checked_sub(png.len())
                .ok_or_else(|| io::Error::other("RT64 dump byte cap reached"))?;
            publish(&target, &png, false)?;
            metrics.dumped_count.fetch_add(1, Ordering::Relaxed);
        }
        self.written.insert(id, original);
        row.saved = true;
        Ok(())
    }

    pub(super) fn flush(&mut self) -> io::Result<()> {
        if self.rows.is_empty() || (!self.dirty && self.revision == self.store.revision()) {
            return Ok(());
        }
        let snapshot = self.store.snapshot();
        let mut json = String::from("{\"associations\":[");
        for (index, (key, row)) in self.rows.iter().enumerate() {
            let matches = key.id.and_then(|id| {
                snapshot.lookup_foreign(
                    snapshot.rom_sha.as_ref()?,
                    ForeignHashAlgorithm::Rt64,
                    RT64_V5_HASH_VERSION,
                    &format_rt64_hash_hex(id),
                )
            });
            let ambiguous = row.ambiguous || matches.is_some_and(|set| set.len() > 1);
            let unresolved = ambiguous
                || !row.saved
                || snapshot.invalidated.is_some()
                || !matches.is_some_and(|set| set.contains(&row.original));
            let hex = |value: Option<u64>| {
                value.map_or_else(|| "null".into(), |v| format!("\"{v:016x}\""))
            };
            if index > 0 {
                json.push(',');
            }
            // All string fields are fixed-width hexadecimal, never file paths.
            write!(json, r#"{{"rt64_v5":{},"fn64":"{}","format":{},"bit_depth":{},"width":{},"height":{},"tlut_hash":{},"ambiguous":{ambiguous},"unresolved":{unresolved}}}"#,
                hex(key.id), row.original.key, key.format, row.bit_depth, key.width, key.height, hex(row.tlut)).unwrap();
        }
        json.push_str("]}\n");
        ensure_directory(&self.dir)?;
        publish(&self.dir.join(MANIFEST), json.as_bytes(), true)?;
        self.dirty = false;
        self.revision = snapshot.revision;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::texture_pack::tests::{make_tile_binding, TempDir};

    #[test]
    fn workshop_dump_caps_session_files_and_manifest_rows() {
        let dir = TempDir::new("export-cap");
        let root = dir.path().canonicalize().unwrap();
        let mut export = Associations::new(&root, Arc::default()).unwrap();
        export.limit = 2;
        let metrics = DumperMetrics::default();
        let tile = make_tile_binding(0, 1, 1, 1, 4, 1, 0, 0);
        for value in 0..5 {
            let tmem = TmemGpuProjection {
                bytes: [value; 4096],
                validity_words: [u32::MAX; 128],
            };
            let (decoded, _) = decode_tmem_tile(&tmem, tile).unwrap();
            export.record(&tmem, tile, &decoded, &metrics).unwrap();
        }
        export.flush().unwrap();
        assert_eq!(export.rows.len(), 2);
        assert_eq!(metrics.snapshot().dumped_count, 2);
        assert_eq!(fs::read_dir(root).unwrap().count(), 3);
    }

    #[test]
    fn workshop_dump_creates_nested_dirs_and_overwrites_manifest_on_second_flush() {
        let dir = TempDir::new("export-nested");
        let canonical_root = dir.path().canonicalize().unwrap();
        let nested = canonical_root.join("nested").join("deep");
        let mut export = Associations::new(&nested, Arc::default()).unwrap();
        let metrics = DumperMetrics::default();
        let tile = make_tile_binding(0, 1, 1, 1, 4, 1, 0, 0);
        for value in [1u8, 2u8] {
            let tmem = TmemGpuProjection {
                bytes: [value; 4096],
                validity_words: [u32::MAX; 128],
            };
            let (decoded, _) = decode_tmem_tile(&tmem, tile).unwrap();
            export.record(&tmem, tile, &decoded, &metrics).unwrap();
            export.flush().unwrap();
        }
        assert_eq!(export.rows.len(), 2);
        assert_eq!(metrics.snapshot().dumped_count, 2);
        assert_eq!(fs::read_dir(&nested).unwrap().count(), 3);

        // Also verify non-canonicalized paths (e.g. `C:\...` on Windows).
        let direct = dir.path().join("direct").join("child");
        ensure_directory(&direct).unwrap();
        assert!(direct.is_dir());
    }
}
