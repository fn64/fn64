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
pub fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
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

/// Pinned directory handle for confined M2 mod-profile save-state directories
/// (`states/`, `states/<D>/`, and `states/<D>/undo/`).
///
/// Every open, create, directory enumeration, atomic rename, hard link, unlink,
/// and directory fsync runs strictly through `openat`/`fdopendir`/`readdir`/
/// `renameat`/`linkat`/`unlinkat`/`fsync` on the held directory descriptor
/// (zero pathname re-opens and zero symlink traversal). Fails closed on
/// platforms without verified handle-relative state operations.
pub(super) use pinned_dir::PinnedStateDir;

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64"
        )
    )
))]
mod pinned_dir {
    use rustix::fs::{self, AtFlags, Dir, Mode, OFlags};
    use rustix::io::Errno;
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::os::fd::OwnedFd;
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};

    const DIRECTORY: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);

    fn component(name: &str) -> io::Result<&str> {
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\0')
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid confined state filename",
            ));
        }
        Ok(name)
    }

    #[derive(Debug)]
    pub(in super::super) struct PinnedStateDir {
        fd: OwnedFd,
    }

    impl PinnedStateDir {
        pub(in super::super) fn open_root(path: &Path) -> io::Result<Self> {
            if path.as_os_str().as_bytes().contains(&0) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "NUL in state root",
                ));
            }
            Ok(Self {
                fd: fs::open(path, DIRECTORY, Mode::empty())?,
            })
        }

        pub(in super::super) fn open_subdir(&self, name: &str) -> io::Result<Self> {
            Ok(Self {
                fd: fs::openat(&self.fd, component(name)?, DIRECTORY, Mode::empty())?,
            })
        }

        pub(in super::super) fn open_or_create_subdir(&self, name: &str) -> io::Result<Self> {
            match fs::mkdirat(&self.fd, component(name)?, Mode::RWXU) {
                Ok(()) | Err(Errno::EXIST) => self.open_subdir(name),
                Err(err) => Err(err.into()),
            }
        }

        fn open_file(&self, name: &str, flags: OFlags) -> io::Result<File> {
            Ok(File::from(fs::openat(
                &self.fd,
                component(name)?,
                flags | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )?))
        }

        pub(in super::super) fn open_lock(&self, name: &str) -> io::Result<File> {
            let file = self.open_file(name, OFlags::RDWR | OFlags::CREATE)?;
            if !file.metadata()?.file_type().is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "confined state lock is not a regular file",
                ));
            }
            Ok(file)
        }

        pub(in super::super) fn open_read(&self, name: &str) -> io::Result<File> {
            let file = self.open_file(name, OFlags::RDONLY | OFlags::NONBLOCK)?;
            if !file.metadata()?.file_type().is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "confined state entry is not a regular file",
                ));
            }
            Ok(file)
        }

        pub(in super::super) fn list_entry_names(&self) -> io::Result<Vec<String>> {
            // The duplicate shares the pinned descriptor's offset across scans.
            let mut dir = Dir::new(self.fd.try_clone()?)?;
            dir.rewind();
            let mut names = Vec::new();
            for entry in dir {
                let entry = entry?;
                if let Ok(name) = entry.file_name().to_str() {
                    if !matches!(name, "." | "..") {
                        names.push(name.to_owned());
                    }
                }
            }
            Ok(names)
        }

        fn create_new(&self, name: &str) -> io::Result<File> {
            self.open_file(name, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL)
        }

        fn stage(&self, base_name: &str, bytes: &[u8]) -> io::Result<String> {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            loop {
                let serial = NEXT.fetch_add(1, Ordering::Relaxed);
                let tmp_name = format!("{base_name}.{}.{serial}.tmp", std::process::id());
                let mut file = match self.create_new(&tmp_name) {
                    Ok(f) => f,
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(err) => return Err(err),
                };
                let written = file.write_all(bytes).and_then(|()| file.sync_all());
                drop(file);
                return match written {
                    Ok(()) => Ok(tmp_name),
                    Err(err) => {
                        let _ = self.unlink(&tmp_name);
                        Err(err)
                    }
                };
            }
        }

        pub(in super::super) fn write_atomically(
            &self,
            name: &str,
            bytes: &[u8],
        ) -> io::Result<()> {
            let tmp = self.stage(component(name)?, bytes)?;
            if let Err(err) = fs::renameat(&self.fd, tmp.as_str(), &self.fd, name) {
                let _ = self.unlink(&tmp);
                return Err(err.into());
            }
            self.sync();
            Ok(())
        }

        pub(in super::super) fn write_new(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
            let tmp = self.stage(name, bytes)?;
            let linked = self.link_new(&tmp, name);
            let _ = self.unlink(&tmp);
            linked?;
            self.sync();
            Ok(())
        }

        pub(in super::super) fn link_new(&self, from: &str, to: &str) -> io::Result<()> {
            match fs::linkat(
                &self.fd,
                component(from)?,
                &self.fd,
                component(to)?,
                AtFlags::empty(),
            ) {
                Ok(()) => return Ok(()),
                Err(Errno::EXIST) => return Err(Errno::EXIST.into()),
                Err(_) => {}
            }
            // Fallback for filesystems without hard links: copy through pinned `openat`.
            let mut bytes = Vec::new();
            self.open_read(from)?.read_to_end(&mut bytes)?;
            let mut dst = self.create_new(to)?;
            let written = dst.write_all(&bytes).and_then(|()| dst.sync_all());
            drop(dst);
            if written.is_err() {
                let _ = self.unlink(to);
            }
            written
        }

        pub(in super::super) fn unlink(&self, name: &str) -> io::Result<()> {
            fs::unlinkat(&self.fd, component(name)?, AtFlags::empty())?;
            Ok(())
        }

        pub(in super::super) fn entry_exists(&self, name: &str) -> bool {
            match self.open_read(name) {
                Ok(_) => true,
                Err(err) => err.kind() != io::ErrorKind::NotFound,
            }
        }

        pub(in super::super) fn sync(&self) {
            let _ = fs::fsync(&self.fd);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::fs::{symlink, PermissionsExt};

        #[test]
        fn pinned_writes_and_repeated_scans_survive_directory_replacement() -> io::Result<()> {
            let temp = tempfile::tempdir()?;
            let root = PinnedStateDir::open_root(temp.path())?;
            let dir = root.open_or_create_subdir("states")?;
            let original = temp.path().join("original");
            let states = temp.path().join("states");
            std::fs::rename(&states, &original)?;
            std::fs::create_dir(&states)?;
            dir.write_new("slot", b"first")?;
            assert_eq!(
                dir.write_new("slot", b"second").unwrap_err().kind(),
                io::ErrorKind::AlreadyExists
            );
            let mut first = dir.open_read("slot")?;
            dir.write_atomically("slot", b"second")?;
            let mut contents = Vec::new();
            first.read_to_end(&mut contents)?;
            assert_eq!(contents, b"first");
            assert_eq!(std::fs::read(original.join("slot"))?, b"second");
            assert_eq!(std::fs::read_dir(states)?.count(), 0);
            for _ in 0..2 {
                assert_eq!(dir.list_entry_names()?, ["slot"]);
            }
            for path in [&original, &original.join("slot")] {
                assert_eq!(std::fs::metadata(path)?.permissions().mode() & 0o077, 0);
            }
            dir.unlink("slot")?;
            assert!(dir.list_entry_names()?.is_empty());
            Ok(())
        }

        #[test]
        fn pinned_operations_reject_links_and_invalid_components() -> io::Result<()> {
            let temp = tempfile::tempdir()?;
            let dir = PinnedStateDir::open_root(temp.path())?;
            symlink(temp.path(), temp.path().join("sub"))?;
            assert!(dir.open_or_create_subdir("sub").is_err());
            assert!(PinnedStateDir::open_root(&temp.path().join("sub")).is_err());
            dir.write_new("file", b"keep")?;
            symlink("file", temp.path().join("link"))?;
            assert!(dir.open_read("link").is_err());
            assert!(dir.open_lock("link").is_err());
            assert_eq!(
                dir.write_new("link", b"new").unwrap_err().kind(),
                io::ErrorKind::AlreadyExists
            );
            dir.write_atomically("link", b"replace")?;
            assert_eq!(std::fs::read(temp.path().join("file"))?, b"keep");
            for name in ["", ".", "..", "sub/file", "a\0b"] {
                assert_eq!(
                    dir.open_read(name).unwrap_err().kind(),
                    io::ErrorKind::InvalidInput
                );
                assert_eq!(
                    dir.write_atomically(name, b"bad").unwrap_err().kind(),
                    io::ErrorKind::InvalidInput
                );
            }
            assert_eq!(dir.list_entry_names()?.len(), 3);
            Ok(())
        }
    }
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64"
        )
    )
)))]
mod pinned_dir {
    use std::fs::File;
    use std::io;
    use std::path::Path;

    fn unsupported(op: &str) -> io::Error {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("pinned handle-relative state {op} is unavailable on this platform"),
        )
    }

    #[derive(Debug)]
    pub(in super::super) struct PinnedStateDir;

    impl PinnedStateDir {
        pub(in super::super) fn open_root(_path: &Path) -> io::Result<Self> {
            Err(unsupported("confinement"))
        }

        pub(in super::super) fn open_subdir(&self, _name: &str) -> io::Result<Self> {
            Err(unsupported("confinement"))
        }

        pub(in super::super) fn open_or_create_subdir(&self, _name: &str) -> io::Result<Self> {
            Err(unsupported("confinement"))
        }

        pub(in super::super) fn open_lock(&self, _name: &str) -> io::Result<File> {
            Err(unsupported("lock"))
        }

        pub(in super::super) fn open_read(&self, _name: &str) -> io::Result<File> {
            Err(unsupported("read"))
        }

        pub(in super::super) fn list_entry_names(&self) -> io::Result<Vec<String>> {
            Err(unsupported("enumeration"))
        }

        pub(in super::super) fn write_atomically(
            &self,
            _name: &str,
            _bytes: &[u8],
        ) -> io::Result<()> {
            Err(unsupported("rename"))
        }

        pub(in super::super) fn write_new(&self, _name: &str, _bytes: &[u8]) -> io::Result<()> {
            Err(unsupported("create"))
        }

        pub(in super::super) fn link_new(&self, _from: &str, _to: &str) -> io::Result<()> {
            Err(unsupported("link"))
        }

        pub(in super::super) fn unlink(&self, _name: &str) -> io::Result<()> {
            Err(unsupported("unlink"))
        }

        pub(in super::super) fn entry_exists(&self, _name: &str) -> bool {
            false
        }

        pub(in super::super) fn sync(&self) {}
    }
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
