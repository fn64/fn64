//! Durable file steps that never write through, follow or replace a file they
//! did not create.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Replace `path` whole or not at all.
pub fn write_atomically(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let staged = stage(path, bytes)?;
    if let Err(error) = fs::rename(&staged, path) {
        let _ = fs::remove_file(&staged);
        return Err(error);
    }
    sync_parent(path);
    Ok(())
}

/// Write `path` whole, or fail with `AlreadyExists` if anything has that name.
pub(super) fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let staged = stage(path, bytes)?;
    let published = link_new(&staged, path);
    let _ = fs::remove_file(&staged);
    published?;
    sync_parent(path);
    Ok(())
}

/// Give the file `from` the additional name `to`, or fail with `AlreadyExists`
/// if anything has that name. The caller syncs the directory, then removes
/// `from`; a stop in between leaves the file under both names.
///
/// A hard link is the one primitive that refuses an existing name on every
/// host: `link` on Unix, `CreateHardLinkW` on Windows. `std::fs::rename`
/// replaces on both. A filesystem without hard links (exFAT) gets a synced copy
/// into a file created with `O_EXCL` / `CREATE_NEW`.
pub(super) fn link_new(from: &Path, to: &Path) -> io::Result<()> {
    match fs::hard_link(from, to) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => copy_new(from, to),
        linked => linked,
    }
}

fn copy_new(from: &Path, to: &Path) -> io::Result<()> {
    let mut bytes = Vec::new();
    File::open(from)?.read_to_end(&mut bytes)?;
    let mut file = OpenOptions::new().write(true).create_new(true).open(to)?;
    let written = file.write_all(&bytes).and_then(|()| file.sync_all());
    drop(file);
    if written.is_err() {
        let _ = fs::remove_file(to);
    }
    written
}

/// Write and sync `bytes` in a new file beside `path`.
fn stage(path: &Path, bytes: &[u8]) -> io::Result<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    fs::create_dir_all(parent(path))?;
    loop {
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        name.push(format!(".{}.{serial}.tmp", std::process::id()));
        let staged = path.with_file_name(name);
        let mut file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        let written = file.write_all(bytes).and_then(|()| file.sync_all());
        drop(file);
        return match written {
            Ok(()) => Ok(staged),
            Err(error) => {
                let _ = fs::remove_file(&staged);
                Err(error)
            }
        };
    }
}

/// Make created, renamed and removed names durable. Windows cannot open a
/// directory this way, and some filesystems refuse to sync one.
pub(super) fn sync_dir(directory: &Path) {
    if let Ok(directory) = File::open(directory) {
        let _ = directory.sync_all();
    }
}

fn sync_parent(path: &Path) {
    sync_dir(parent(path));
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publishing_refuses_an_existing_name_and_leaves_no_staged_file() {
        let root = tempfile::tempdir().expect("temp dir");
        let (from, to) = (root.path().join("from"), root.path().join("to"));
        fs::write(&to, b"theirs").expect("write");
        fs::write(&from, b"ours").expect("write");
        for refused in [
            write_new(&to, b"ours"),
            link_new(&from, &to),
            copy_new(&from, &to),
        ] {
            assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        }
        assert_eq!(fs::read(&to).expect("to"), b"theirs");
        assert_eq!(fs::read(&from).expect("from"), b"ours");
        assert_eq!(fs::read_dir(root.path()).expect("dir").count(), 2);

        // The path for filesystems without hard links publishes the same bytes.
        fs::remove_file(&to).expect("remove");
        copy_new(&from, &to).expect("copy");
        assert_eq!(fs::read(&to).expect("to"), b"ours");
    }

    #[cfg(unix)]
    #[test]
    fn staging_never_writes_through_an_existing_name() {
        let root = tempfile::tempdir().expect("temp dir");
        let victim = root.path().join("victim");
        fs::write(&victim, b"keep").expect("write");
        for serial in 0..64 {
            let name = format!("new.{}.{serial}.tmp", std::process::id());
            std::os::unix::fs::symlink(&victim, root.path().join(name)).expect("symlink");
        }
        write_atomically(&root.path().join("new"), b"replacement").expect("write");
        write_new(&root.path().join("new2"), b"new").expect("write");
        assert_eq!(fs::read(&victim).expect("victim"), b"keep");
        assert_eq!(
            fs::read(root.path().join("new")).expect("new"),
            b"replacement"
        );
    }
}
