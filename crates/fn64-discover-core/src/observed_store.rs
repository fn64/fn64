//! Private on-disk persistence for Source 5 (`PlayObserved`) observed code
//! stores (`observed/index.json`, `observed/plan.json`, `observed/pages/*.bin`).
//!
//! Files are private to the owner (`0o700` directories, `0o600` files on Unix),
//! updated atomically via temp-file + rename under `observed.lock`, and bounded
//! to `MAX_OBSERVED_PAGES_IN_MEM` pages (<= 16 MiB) per ROM via orphan pruning.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use fn64_cpu_runtime::observed::{hex_digest_bytes, is_sha256_hex};
use fn64_cpu_runtime::{
    ObservedCodeIndexV1, ObservedCodeSnapshot, ObservedPlanBuildStats, ObservedPlanError,
    ObservedPlanLimits, ObservedPlanV1, OBSERVED_CODE_INDEX_SCHEMA_V1,
};
use sha2::{Digest, Sha256};

pub const OBSERVED_LOCK_FILE: &str = "observed.lock";
pub const OBSERVED_INDEX_FILE: &str = "index.json";
pub const OBSERVED_PLAN_FILE: &str = "plan.json";
pub const OBSERVED_PAGES_DIR: &str = "pages";

#[derive(Debug, thiserror::Error)]
pub enum ObservedStoreError {
    #[error("invalid ROM SHA-256 hex digest {value:?}")]
    InvalidRomDigest { value: String },
    #[error("observed store belongs to ROM {actual}, not {expected}")]
    RomMismatch { expected: String, actual: String },
    #[error("observed store at {} has neither {OBSERVED_PLAN_FILE} nor {OBSERVED_INDEX_FILE}", path.display())]
    MissingStoreFiles { path: PathBuf },
    #[error("observed store I/O error at {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("observed store JSON error at {}: {source}", path.display())]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error(transparent)]
    Plan(#[from] ObservedPlanError),
}

/// Validated observed plan together with integrity-checked raw big-endian page
/// blobs keyed by lowercase 64-hex `page_sha256`.
#[derive(Clone, Debug)]
pub struct LoadedObservedStore {
    pub plan: ObservedPlanV1,
    pub stats: Option<ObservedPlanBuildStats>,
    pub page_bytes: BTreeMap<String, Vec<u8>>,
    pub missing_or_corrupt_blobs: usize,
}

/// Merge `snapshot` into `<store_dir>/index.json`, persist raw `.bin` blobs in
/// `<store_dir>/pages/`, compute and persist `<store_dir>/plan.json`, and prune
/// unreferenced `.bin` blobs.
pub fn write_observed_snapshot(
    store_dir: &Path,
    rom_sha256: &str,
    snapshot: &ObservedCodeSnapshot,
    limits: ObservedPlanLimits,
) -> Result<ObservedPlanV1, ObservedStoreError> {
    if !is_sha256_hex(rom_sha256) {
        return Err(ObservedStoreError::InvalidRomDigest {
            value: rom_sha256.to_owned(),
        });
    }
    ensure_private_dir(store_dir)?;
    let pages_dir = store_dir.join(OBSERVED_PAGES_DIR);
    ensure_private_dir(&pages_dir)?;

    let lock = open_lock_file(store_dir)?;
    lock.lock().map_err(|source| ObservedStoreError::Io {
        path: store_dir.join(OBSERVED_LOCK_FILE),
        source,
    })?;

    let index_path = store_dir.join(OBSERVED_INDEX_FILE);
    let mut index = if index_path.is_file() {
        let raw = fs::read(&index_path).map_err(|source| ObservedStoreError::Io {
            path: index_path.clone(),
            source,
        })?;
        match serde_json::from_slice::<ObservedCodeIndexV1>(&raw) {
            Ok(existing) if existing.schema == OBSERVED_CODE_INDEX_SCHEMA_V1 => {
                if existing.rom_sha256 != rom_sha256 {
                    return Err(ObservedStoreError::RomMismatch {
                        expected: rom_sha256.to_owned(),
                        actual: existing.rom_sha256,
                    });
                }
                existing
            }
            // Recover cleanly from corrupt/legacy index instead of blocking sessions.
            _ => ObservedCodeIndexV1::new(rom_sha256),
        }
    } else {
        ObservedCodeIndexV1::new(rom_sha256)
    };

    // Persist new page blobs before publishing index/plan so every referenced
    // digest is already intact on disk.
    let volatile: BTreeSet<u32> = index
        .volatile_va_pages
        .iter()
        .chain(snapshot.volatile_va_pages.iter())
        .copied()
        .collect();
    for page in &snapshot.pages {
        if volatile.contains(&page.va_start) || volatile.contains(&(page.va_start & !0xfff)) {
            continue;
        }
        if page.bytes.len() != page.byte_len as usize {
            continue;
        }
        let digest = page.page_sha256_hex();
        let blob_path = pages_dir.join(format!("{digest}.bin"));
        if blob_matches(&blob_path, page.byte_len as usize, &digest) {
            continue;
        }
        write_atomic_private(&blob_path, &page.bytes)?;
    }

    index.merge_snapshot(snapshot);
    let (plan, _stats) = ObservedPlanV1::from_index(&index, limits)?;

    let index_bytes = serde_json::to_vec_pretty(&index).map_err(|source| ObservedStoreError::Json {
        path: index_path.clone(),
        source,
    })?;
    write_atomic_private(&index_path, &index_bytes)?;

    let plan_path = store_dir.join(OBSERVED_PLAN_FILE);
    let plan_bytes = serde_json::to_vec_pretty(&plan).map_err(|source| ObservedStoreError::Json {
        path: plan_path.clone(),
        source,
    })?;
    write_atomic_private(&plan_path, &plan_bytes)?;

    // Prune orphan/evicted page blobs so on-disk storage stays strictly bounded.
    let live_digests: BTreeSet<&str> = index.pages.iter().map(|p| p.page_sha256.as_str()).collect();
    prune_unreferenced_blobs(&pages_dir, &live_digests);

    Ok(plan)
}

/// Read and validate `<store_dir>/plan.json` for `expected_rom_sha256`.
pub fn read_observed_plan(
    store_dir: &Path,
    expected_rom_sha256: &str,
) -> Result<ObservedPlanV1, ObservedStoreError> {
    if !is_sha256_hex(expected_rom_sha256) {
        return Err(ObservedStoreError::InvalidRomDigest {
            value: expected_rom_sha256.to_owned(),
        });
    }
    let plan_path = store_dir.join(OBSERVED_PLAN_FILE);
    let raw = fs::read(&plan_path).map_err(|source| ObservedStoreError::Io {
        path: plan_path.clone(),
        source,
    })?;
    let plan: ObservedPlanV1 =
        serde_json::from_slice(&raw).map_err(|source| ObservedStoreError::Json {
            path: plan_path,
            source,
        })?;
    plan.validate(expected_rom_sha256)?;
    Ok(plan)
}

/// Load a validated [`ObservedPlanV1`] and all integrity-verified raw page
/// blobs from `store_dir`.
///
/// When `limits_override` is `Some(limits)` and `index.json` exists, re-ranks
/// from `index.json` under those limits; otherwise loads `plan.json` (falling
/// back to ranking `index.json` with default limits if `plan.json` is absent).
/// Missing or corrupted page blobs are skipped and tallied rather than aborting
/// a native build.
pub fn load_observed_plan_and_blobs(
    store_dir: &Path,
    expected_rom_sha256: &str,
    limits_override: Option<ObservedPlanLimits>,
) -> Result<LoadedObservedStore, ObservedStoreError> {
    if !is_sha256_hex(expected_rom_sha256) {
        return Err(ObservedStoreError::InvalidRomDigest {
            value: expected_rom_sha256.to_owned(),
        });
    }
    let lock_path = store_dir.join(OBSERVED_LOCK_FILE);
    let _lock = if lock_path.exists() {
        let file = OpenOptions::new()
            .read(true)
            .open(&lock_path)
            .map_err(|source| ObservedStoreError::Io {
                path: lock_path.clone(),
                source,
            })?;
        file.lock_shared().map_err(|source| ObservedStoreError::Io {
            path: lock_path,
            source,
        })?;
        Some(file)
    } else {
        None
    };

    let index_path = store_dir.join(OBSERVED_INDEX_FILE);
    let plan_path = store_dir.join(OBSERVED_PLAN_FILE);

    let (plan, stats) = if let Some(limits) = limits_override {
        if index_path.is_file() {
            let index = read_index(&index_path, expected_rom_sha256)?;
            let (plan, stats) = ObservedPlanV1::from_index(&index, limits)?;
            (plan, Some(stats))
        } else if plan_path.is_file() {
            let mut plan = read_observed_plan(store_dir, expected_rom_sha256)?;
            // If only plan.json exists and caller supplied tighter limits,
            // enforce them deterministically by treating plan pages as an index.
            let mut synthetic = ObservedCodeIndexV1::new(expected_rom_sha256);
            synthetic.total_dynamic_instructions = plan.total_dynamic_instructions;
            synthetic.pages = plan
                .pages
                .drain(..)
                .map(|p| fn64_cpu_runtime::ObservedPageRecord {
                    va_start: p.va_start,
                    pa_start: p.pa_start,
                    byte_len: p.byte_len,
                    addr_space: fn64_cpu_runtime::ObservedAddrSpace::DirectKseg0,
                    page_sha256: p.page_sha256,
                    executed_instructions: p.executed_instructions,
                    executions: p.executions,
                    admissions: p.admissions,
                    executed_words: p.executed_words,
                    sessions_seen: 1,
                })
                .collect();
            let (reranked, stats) = ObservedPlanV1::from_index(&synthetic, limits)?;
            (reranked, Some(stats))
        } else {
            return Err(ObservedStoreError::MissingStoreFiles {
                path: store_dir.to_path_buf(),
            });
        }
    } else if plan_path.is_file() {
        (read_observed_plan(store_dir, expected_rom_sha256)?, None)
    } else if index_path.is_file() {
        let index = read_index(&index_path, expected_rom_sha256)?;
        let (plan, stats) = ObservedPlanV1::from_index(&index, ObservedPlanLimits::default())?;
        (plan, Some(stats))
    } else {
        return Err(ObservedStoreError::MissingStoreFiles {
            path: store_dir.to_path_buf(),
        });
    };

    plan.validate(expected_rom_sha256)?;

    let pages_dir = store_dir.join(OBSERVED_PAGES_DIR);
    let mut page_bytes = BTreeMap::new();
    let mut missing_or_corrupt_blobs = 0usize;

    for page in &plan.pages {
        if page_bytes.contains_key(&page.page_sha256) {
            continue;
        }
        let blob_path = pages_dir.join(format!("{}.bin", page.page_sha256));
        match fs::read(&blob_path) {
            Ok(bytes)
                if bytes.len() == page.byte_len as usize
                    && hex_digest_bytes(&Sha256::digest(&bytes).into()) == page.page_sha256 =>
            {
                page_bytes.insert(page.page_sha256.clone(), bytes);
            }
            _ => {
                missing_or_corrupt_blobs += 1;
            }
        }
    }

    Ok(LoadedObservedStore {
        plan,
        stats,
        page_bytes,
        missing_or_corrupt_blobs,
    })
}

fn read_index(
    index_path: &Path,
    expected_rom_sha256: &str,
) -> Result<ObservedCodeIndexV1, ObservedStoreError> {
    let raw = fs::read(index_path).map_err(|source| ObservedStoreError::Io {
        path: index_path.to_path_buf(),
        source,
    })?;
    let index: ObservedCodeIndexV1 =
        serde_json::from_slice(&raw).map_err(|source| ObservedStoreError::Json {
            path: index_path.to_path_buf(),
            source,
        })?;
    if index.rom_sha256 != expected_rom_sha256 {
        return Err(ObservedStoreError::RomMismatch {
            expected: expected_rom_sha256.to_owned(),
            actual: index.rom_sha256,
        });
    }
    Ok(index)
}

fn ensure_private_dir(path: &Path) -> Result<(), ObservedStoreError> {
    fs::create_dir_all(path).map_err(|source| ObservedStoreError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|source| {
            ObservedStoreError::Io {
                path: path.to_path_buf(),
                source,
            }
        })?;
    }
    Ok(())
}

fn open_lock_file(store_dir: &Path) -> Result<File, ObservedStoreError> {
    let path = store_dir.join(OBSERVED_LOCK_FILE);
    let mut opts = OpenOptions::new();
    opts.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(&path)
        .map_err(|source| ObservedStoreError::Io { path, source })
}

fn blob_matches(path: &Path, expected_len: usize, expected_sha256: &str) -> bool {
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    bytes.len() == expected_len
        && hex_digest_bytes(&Sha256::digest(&bytes).into()) == expected_sha256
}

fn write_atomic_private(path: &Path, bytes: &[u8]) -> Result<(), ObservedStoreError> {
    static NEXT_TMP: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("observed");
    let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".tmp-{}-{}-{name}", std::process::id(), seq));

    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let write_res = (|| -> std::io::Result<()> {
        let mut file = opts.open(&tmp)?;
        file.write_all(bytes)?;
        file.flush()?;
        Ok(())
    })();
    if let Err(source) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(ObservedStoreError::Io { path: tmp, source });
    }
    if let Err(source) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(ObservedStoreError::Io {
            path: path.to_path_buf(),
            source,
        });
    }
    Ok(())
}

fn prune_unreferenced_blobs(pages_dir: &Path, live_digests: &BTreeSet<&str>) {
    let Ok(entries) = fs::read_dir(pages_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with(".tmp-") {
            let _ = fs::remove_file(&path);
            continue;
        }
        if let Some(stem) = name.strip_suffix(".bin") {
            if !live_digests.contains(stem) {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_cpu_runtime::{
        ObservedAddrSpace, ObservedPageSnapshot, OBSERVED_PAGE_BYTES,
    };

    fn temp_store_dir(label: &str) -> PathBuf {
        static NEXT_DIR: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "fn64-observed-store-{label}-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn make_page(va: u32, fill: u8, instrs: u64) -> ObservedPageSnapshot {
        let pa = va & 0x1fff_ffff;
        let bytes = vec![fill; OBSERVED_PAGE_BYTES as usize];
        let digest: [u8; 32] = Sha256::digest(&bytes).into();
        let mut bitmap = [0u64; 16];
        bitmap[0] = 0xff;
        ObservedPageSnapshot {
            va_start: va,
            pa_start: pa,
            byte_len: OBSERVED_PAGE_BYTES,
            addr_space: ObservedAddrSpace::DirectKseg0,
            page_sha256: digest,
            bytes,
            executed_instructions: instrs,
            executions: instrs / 4 + 1,
            admissions: 1,
            executed_word_bitmap: bitmap,
        }
    }

    #[test]
    fn round_trip_persists_plan_and_blobs_and_detects_corruption() {
        let dir = temp_store_dir("roundtrip");
        let rom_sha = "b".repeat(64);
        let p1 = make_page(0x8020_0000, 0x11, 200_000);
        let p2 = make_page(0x8021_0000, 0x22, 100_000);
        let snap = ObservedCodeSnapshot {
            pages: vec![p1.clone(), p2.clone()],
            volatile_va_pages: Vec::new(),
            total_dynamic_instructions: 300_000,
            dropped_pages: 0,
        };

        let plan = write_observed_snapshot(&dir, &rom_sha, &snap, ObservedPlanLimits::default())
            .unwrap();
        assert_eq!(plan.pages.len(), 2);
        assert_eq!(plan.pages[0].va_start, 0x8020_0000);

        let loaded = load_observed_plan_and_blobs(&dir, &rom_sha, None).unwrap();
        assert_eq!(loaded.plan, plan);
        assert_eq!(loaded.missing_or_corrupt_blobs, 0);
        assert_eq!(loaded.page_bytes.get(&p1.page_sha256_hex()), Some(&p1.bytes));
        assert_eq!(loaded.page_bytes.get(&p2.page_sha256_hex()), Some(&p2.bytes));

        // Corrupt one blob on disk: loader skips it cleanly without failing the build.
        let bad_blob = dir
            .join(OBSERVED_PAGES_DIR)
            .join(format!("{}.bin", p2.page_sha256_hex()));
        fs::write(&bad_blob, vec![0x99u8; OBSERVED_PAGE_BYTES as usize]).unwrap();
        let reloaded = load_observed_plan_and_blobs(&dir, &rom_sha, None).unwrap();
        assert_eq!(reloaded.missing_or_corrupt_blobs, 1);
        assert!(reloaded.page_bytes.contains_key(&p1.page_sha256_hex()));
        assert!(!reloaded.page_bytes.contains_key(&p2.page_sha256_hex()));

        // Wrong ROM SHA is rejected loudly.
        let wrong_rom = "c".repeat(64);
        assert!(matches!(
            load_observed_plan_and_blobs(&dir, &wrong_rom, None),
            Err(ObservedStoreError::Plan(ObservedPlanError::RomMismatch { .. }))
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn re_ranking_with_custom_limits_updates_digest_and_prunes_volatile_blobs() {
        let dir = temp_store_dir("rerank");
        let rom_sha = "d".repeat(64);
        let p1 = make_page(0x8020_0000, 0x11, 500_000);
        let p2 = make_page(0x8022_0000, 0x22, 100_000);
        let snap1 = ObservedCodeSnapshot {
            pages: vec![p1.clone(), p2.clone()],
            volatile_va_pages: Vec::new(),
            total_dynamic_instructions: 600_000,
            dropped_pages: 0,
        };
        let plan1 = write_observed_snapshot(&dir, &rom_sha, &snap1, ObservedPlanLimits::default())
            .unwrap();

        let tight = ObservedPlanLimits {
            word_limit: 1024,
            ..ObservedPlanLimits::default()
        };
        let loaded_tight = load_observed_plan_and_blobs(&dir, &rom_sha, Some(tight)).unwrap();
        assert_eq!(loaded_tight.plan.pages.len(), 1);
        assert_eq!(loaded_tight.plan.pages[0].va_start, 0x8020_0000);
        assert_ne!(loaded_tight.plan.plan_sha256, plan1.plan_sha256);

        // Session 2 marks 0x8022_0000 volatile -> its blob gets pruned from disk.
        let snap2 = ObservedCodeSnapshot {
            pages: vec![p1.clone()],
            volatile_va_pages: vec![0x8022_0000],
            total_dynamic_instructions: 500_000,
            dropped_pages: 0,
        };
        let plan2 = write_observed_snapshot(&dir, &rom_sha, &snap2, ObservedPlanLimits::default())
            .unwrap();
        assert_eq!(plan2.pages.len(), 1);
        assert!(!dir
            .join(OBSERVED_PAGES_DIR)
            .join(format!("{}.bin", p2.page_sha256_hex()))
            .exists());
        assert!(dir
            .join(OBSERVED_PAGES_DIR)
            .join(format!("{}.bin", p1.page_sha256_hex()))
            .exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
