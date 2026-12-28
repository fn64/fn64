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

/// Pinned directory handle for confined M2 mod-profile save-state directories
/// (`states/`, `states/<D>/`, and `states/<D>/undo/`).
///
/// Every open, create, atomic rename, hard link, unlink, and directory fsync
/// runs strictly through `openat`/`renameat`/`linkat`/`unlinkat`/`fsync` on
/// the held directory descriptor (zero pathname re-opens and zero symlink
/// traversal). Fails closed on non-Unix platforms where handle-relative
/// `openat` confinement cannot be established.
#[derive(Debug)]
pub(super) struct PinnedStateDir {
    #[cfg(unix)]
    fd: std::os::unix::io::OwnedFd,
}

#[cfg(unix)]
mod unix_sys {
    use std::ffi::{c_char, c_int, c_uint, CString};
    use std::io;

    pub(super) const O_RDONLY: c_int = 0;
    pub(super) const O_WRONLY: c_int = 1;
    pub(super) const O_RDWR: c_int = 2;

    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    pub(super) const O_NONBLOCK: c_int = 0x0004;
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    pub(super) const O_NOFOLLOW: c_int = 0x0100;
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    pub(super) const O_CREAT: c_int = 0x0200;
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    pub(super) const O_EXCL: c_int = 0x0800;
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    pub(super) const O_DIRECTORY: c_int = 0x0010_0000;
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    pub(super) const O_CLOEXEC: c_int = 0x0100_0000;

    #[cfg(target_os = "linux")]
    pub(super) const O_CREAT: c_int = 0o100;
    #[cfg(target_os = "linux")]
    pub(super) const O_EXCL: c_int = 0o200;
    #[cfg(target_os = "linux")]
    pub(super) const O_NONBLOCK: c_int = 0o4000;
    #[cfg(target_os = "linux")]
    pub(super) const O_CLOEXEC: c_int = 0o2_000_000;
    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
    pub(super) const O_DIRECTORY: c_int = 0o40_000;
    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
    pub(super) const O_NOFOLLOW: c_int = 0o100_000;
    #[cfg(all(
        target_os = "linux",
        not(any(target_arch = "aarch64", target_arch = "arm"))
    ))]
    pub(super) const O_DIRECTORY: c_int = 0o200_000;
    #[cfg(all(
        target_os = "linux",
        not(any(target_arch = "aarch64", target_arch = "arm"))
    ))]
    pub(super) const O_NOFOLLOW: c_int = 0o400_000;

    extern "C" {
        pub(super) fn open(path: *const c_char, oflag: c_int, ...) -> c_int;
        pub(super) fn openat(dirfd: c_int, path: *const c_char, oflag: c_int, ...) -> c_int;
        pub(super) fn mkdirat(dirfd: c_int, path: *const c_char, mode: c_uint) -> c_int;
        pub(super) fn renameat(
            olddirfd: c_int,
            oldpath: *const c_char,
            newdirfd: c_int,
            newpath: *const c_char,
        ) -> c_int;
        pub(super) fn linkat(
            olddirfd: c_int,
            oldpath: *const c_char,
            newdirfd: c_int,
            newpath: *const c_char,
            flags: c_int,
        ) -> c_int;
        pub(super) fn unlinkat(dirfd: c_int, path: *const c_char, flags: c_int) -> c_int;
        pub(super) fn fsync(fd: c_int) -> c_int;
    }

    pub(super) fn c_component(name: &str) -> io::Result<CString> {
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
        CString::new(name)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in state filename"))
    }
}

impl PinnedStateDir {
    pub(super) fn open_root(path: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt as _;
            use std::os::unix::io::{FromRawFd as _, OwnedFd};

            let c_path = CString::new(path.as_os_str().as_bytes())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in state root"))?;
            let fd = unsafe {
                unix_sys::open(
                    c_path.as_ptr(),
                    unix_sys::O_RDONLY
                        | unix_sys::O_DIRECTORY
                        | unix_sys::O_NOFOLLOW
                        | unix_sys::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `fd` is a freshly opened owned descriptor >= 0.
            Ok(Self {
                fd: unsafe { OwnedFd::from_raw_fd(fd) },
            })
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "pinned handle-relative state confinement is unavailable on this platform",
            ))
        }
    }

    pub(super) fn open_subdir(&self, name: &str) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::io::{AsRawFd as _, FromRawFd as _, OwnedFd};
            let c_name = unix_sys::c_component(name)?;
            let fd = unsafe {
                unix_sys::openat(
                    self.fd.as_raw_fd(),
                    c_name.as_ptr(),
                    unix_sys::O_RDONLY
                        | unix_sys::O_DIRECTORY
                        | unix_sys::O_NOFOLLOW
                        | unix_sys::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `fd` is a freshly opened owned descriptor >= 0.
            Ok(Self {
                fd: unsafe { OwnedFd::from_raw_fd(fd) },
            })
        }
        #[cfg(not(unix))]
        {
            let _ = name;
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "pinned handle-relative state confinement is unavailable on this platform",
            ))
        }
    }

    pub(super) fn open_or_create_subdir(&self, name: &str) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd as _;
            let c_name = unix_sys::c_component(name)?;
            let rc = unsafe { unix_sys::mkdirat(self.fd.as_raw_fd(), c_name.as_ptr(), 0o700) };
            if rc != 0 {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::AlreadyExists {
                    return Err(err);
                }
            }
            self.open_subdir(name)
        }
        #[cfg(not(unix))]
        {
            let _ = name;
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "pinned handle-relative state confinement is unavailable on this platform",
            ))
        }
    }

    pub(super) fn open_lock(&self, name: &str) -> io::Result<File> {
        #[cfg(unix)]
        {
            use std::os::unix::io::{AsRawFd as _, FromRawFd as _, OwnedFd};
            let c_name = unix_sys::c_component(name)?;
            let fd = unsafe {
                unix_sys::openat(
                    self.fd.as_raw_fd(),
                    c_name.as_ptr(),
                    unix_sys::O_RDWR
                        | unix_sys::O_CREAT
                        | unix_sys::O_NOFOLLOW
                        | unix_sys::O_CLOEXEC,
                    0o600u32,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `fd` is a freshly opened owned descriptor >= 0.
            let file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
            if !file.metadata()?.file_type().is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "confined state lock is not a regular file",
                ));
            }
            Ok(file)
        }
        #[cfg(not(unix))]
        {
            let _ = name;
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "pinned handle-relative state lock is unavailable on this platform",
            ))
        }
    }

    pub(super) fn open_read(&self, name: &str) -> io::Result<File> {
        #[cfg(unix)]
        {
            use std::os::unix::io::{AsRawFd as _, FromRawFd as _, OwnedFd};
            let c_name = unix_sys::c_component(name)?;
            let fd = unsafe {
                unix_sys::openat(
                    self.fd.as_raw_fd(),
                    c_name.as_ptr(),
                    unix_sys::O_RDONLY
                        | unix_sys::O_NOFOLLOW
                        | unix_sys::O_NONBLOCK
                        | unix_sys::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `fd` is a freshly opened owned descriptor >= 0.
            let file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
            if !file.metadata()?.file_type().is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "confined state entry is not a regular file",
                ));
            }
            Ok(file)
        }
        #[cfg(not(unix))]
        {
            let _ = name;
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "pinned handle-relative state read is unavailable on this platform",
            ))
        }
    }

    fn create_new(&self, name: &str) -> io::Result<File> {
        #[cfg(unix)]
        {
            use std::os::unix::io::{AsRawFd as _, FromRawFd as _, OwnedFd};
            let c_name = unix_sys::c_component(name)?;
            let fd = unsafe {
                unix_sys::openat(
                    self.fd.as_raw_fd(),
                    c_name.as_ptr(),
                    unix_sys::O_WRONLY
                        | unix_sys::O_CREAT
                        | unix_sys::O_EXCL
                        | unix_sys::O_NOFOLLOW
                        | unix_sys::O_CLOEXEC,
                    0o600u32,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `fd` is a freshly opened owned descriptor >= 0.
            Ok(File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
        }
        #[cfg(not(unix))]
        {
            let _ = name;
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "pinned handle-relative state create is unavailable on this platform",
            ))
        }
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

    pub(super) fn write_atomically(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        let tmp = self.stage(name, bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd as _;
            let c_tmp = unix_sys::c_component(&tmp)?;
            let c_dst = unix_sys::c_component(name)?;
            let rc = unsafe {
                unix_sys::renameat(
                    self.fd.as_raw_fd(),
                    c_tmp.as_ptr(),
                    self.fd.as_raw_fd(),
                    c_dst.as_ptr(),
                )
            };
            if rc != 0 {
                let err = io::Error::last_os_error();
                let _ = self.unlink(&tmp);
                return Err(err);
            }
            self.sync();
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let _ = (tmp, name);
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "pinned handle-relative rename is unavailable on this platform",
            ))
        }
    }

    pub(super) fn write_new(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        let tmp = self.stage(name, bytes)?;
        let linked = self.link_new(&tmp, name);
        let _ = self.unlink(&tmp);
        linked?;
        self.sync();
        Ok(())
    }

    pub(super) fn link_new(&self, from: &str, to: &str) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd as _;
            let c_from = unix_sys::c_component(from)?;
            let c_to = unix_sys::c_component(to)?;
            let rc = unsafe {
                unix_sys::linkat(
                    self.fd.as_raw_fd(),
                    c_from.as_ptr(),
                    self.fd.as_raw_fd(),
                    c_to.as_ptr(),
                    0,
                )
            };
            if rc == 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::AlreadyExists {
                return Err(err);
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
        #[cfg(not(unix))]
        {
            let _ = (from, to);
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "pinned handle-relative link is unavailable on this platform",
            ))
        }
    }

    pub(super) fn unlink(&self, name: &str) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd as _;
            let c_name = unix_sys::c_component(name)?;
            let rc = unsafe { unix_sys::unlinkat(self.fd.as_raw_fd(), c_name.as_ptr(), 0) };
            if rc != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let _ = name;
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "pinned handle-relative unlink is unavailable on this platform",
            ))
        }
    }

    pub(super) fn entry_exists(&self, name: &str) -> bool {
        match self.open_read(name) {
            Ok(_) => true,
            Err(err) => err.kind() != io::ErrorKind::NotFound,
        }
    }

    pub(super) fn sync(&self) {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd as _;
            let _ = unsafe { unix_sys::fsync(self.fd.as_raw_fd()) };
        }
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
