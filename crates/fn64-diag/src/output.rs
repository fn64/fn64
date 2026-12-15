//! The census file a probe writes at exit and from its panic hook.

use std::cell::Cell;
use std::fs::File;
use std::io::{self, Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

thread_local! {
    static PUBLISHING: Cell<bool> = const { Cell::new(false) };
}

/// One run's census output, written through one handle: the one the probe
/// validated when it claimed the path ([`Self::new`]), or the one the first
/// write creates ([`Self::at_path`]). The name is never reopened.
///
/// Each write takes the snapshot and rewrites the whole file under one lock.
/// That closes two interleavings between an exit writer and a panic hook on
/// another thread (the render worker): a snapshot taken before the other
/// writer's hits landing after them on disk, and two writes interleaving into
/// one malformed document. After a successful write the file holds the
/// snapshot of whichever write took the lock last; a write that fails after
/// truncating can leave it empty or partial, and returns the error.
pub struct CensusFile {
    file: Mutex<Sink>,
}

enum Sink {
    Pending(PathBuf),
    Open(File),
}

impl CensusFile {
    pub fn new(file: File) -> Self {
        Self {
            file: Mutex::new(Sink::Open(file)),
        }
    }

    /// Created by the first write, so a run killed before any write leaves no
    /// file: readers that treat an existing census as a complete document
    /// (`scripts/check-timing-invariants.py`) see it as missing, not corrupt.
    pub fn at_path(path: &Path) -> Self {
        Self {
            file: Mutex::new(Sink::Pending(path.to_owned())),
        }
    }

    /// Rewrite the file with [`crate::snapshot_json`].
    pub fn write_snapshot(&self) -> io::Result<()> {
        self.publish(crate::snapshot_json)
    }

    /// A panic raised inside this thread's own write (the hook then calls back
    /// in while the lock is held) skips the nested write instead of
    /// deadlocking; the outer write was already unwinding.
    fn publish(&self, snapshot: impl FnOnce() -> String) -> io::Result<()> {
        if PUBLISHING.with(Cell::get) {
            return Ok(());
        }
        let mut sink = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        PUBLISHING.with(|flag| flag.set(true));
        let _reset = ResetOnDrop;
        let json = snapshot();
        if let Sink::Pending(path) = &*sink {
            *sink = Sink::Open(File::create(path)?);
        }
        let Sink::Open(file) = &mut *sink else {
            unreachable!("opened above")
        };
        file.set_len(0)?;
        file.rewind()?;
        file.write_all(json.as_bytes())?;
        file.flush()
    }
}

struct ResetOnDrop;

impl Drop for ResetOnDrop {
    fn drop(&mut self) {
        PUBLISHING.with(|flag| flag.set(false));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc};

    fn scratch(name: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "fn64-diag-output-{}-{}-{name}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn open(path: &std::path::Path) -> File {
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .unwrap()
    }

    #[test]
    fn at_path_creates_nothing_until_the_first_write_then_keeps_that_handle() {
        let dir = scratch("at-path");
        let path = dir.join("census.json");
        let moved = dir.join("moved.json");
        let census = CensusFile::at_path(&path);
        assert!(
            !path.exists(),
            "a run killed before writing must leave no file"
        );
        census.publish(|| "{\"n\":1}".into()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"n\":1}");
        std::fs::rename(&path, &moved).unwrap();
        census.publish(|| "{\"n\":2}".into()).unwrap();
        assert!(!path.exists(), "later writes reuse the first handle");
        assert_eq!(std::fs::read_to_string(&moved).unwrap(), "{\"n\":2}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_shorter_write_replaces_a_longer_one_whole() {
        let dir = scratch("shorter");
        let path = dir.join("census.json");
        let census = CensusFile::new(open(&path));
        census
            .publish(|| "a much longer first document".into())
            .unwrap();
        census.publish(|| "{}".into()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_replaced_path_leaves_the_replacement_untouched() {
        let dir = scratch("replaced");
        let path = dir.join("census.json");
        let moved = dir.join("moved.json");
        let victim = dir.join("victim");
        std::fs::write(&victim, "keep").unwrap();
        let census = CensusFile::new(open(&path));
        std::fs::rename(&path, &moved).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&victim, &path).unwrap();
        #[cfg(not(unix))]
        std::fs::write(&path, "keep").unwrap();
        census.publish(|| "{\"census\":1}".into()).unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "keep");
        assert_eq!(std::fs::read_to_string(&moved).unwrap(), "{\"census\":1}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Forces the exit/panic race: the first writer is inside its snapshot,
    /// holding the file (observed with `try_lock`), when a second writer
    /// starts. Whenever the second snapshots, the first document must already
    /// be on disk, and the file must end as the second's.
    #[test]
    fn a_concurrent_writer_snapshots_after_the_holder_writes() {
        let dir = scratch("race");
        let path = dir.join("census.json");
        let census = Arc::new(CensusFile::new(open(&path)));
        let (inside_tx, inside_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let holder = {
            let census = Arc::clone(&census);
            std::thread::spawn(move || {
                census
                    .publish(|| {
                        inside_tx.send(()).unwrap();
                        release_rx.recv().unwrap();
                        "{\"writer\":\"first\"}".into()
                    })
                    .unwrap();
            })
        };
        inside_rx.recv().unwrap();
        assert!(
            matches!(
                census.file.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ),
            "the first writer must hold the file while it snapshots"
        );
        let second = {
            let census = Arc::clone(&census);
            let path = path.clone();
            std::thread::spawn(move || {
                census
                    .publish(|| {
                        assert_eq!(
                            std::fs::read_to_string(&path).unwrap(),
                            "{\"writer\":\"first\"}",
                            "second writer snapshotted before the first document was written"
                        );
                        "{\"writer\":\"second\"}".into()
                    })
                    .unwrap();
            })
        };
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        second.join().unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\"writer\":\"second\"}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_nested_write_on_the_same_thread_returns_instead_of_deadlocking() {
        let dir = scratch("nested");
        let path = dir.join("census.json");
        let census = CensusFile::new(open(&path));
        census
            .publish(|| {
                census.publish(|| "inner".into()).unwrap();
                "outer".into()
            })
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "outer");
        census.publish(|| "after".into()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "after");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
