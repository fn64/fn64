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
/// Every open, create, directory enumeration, atomic rename, hard link, unlink,
/// and directory fsync runs strictly through `openat`/`fdopendir`/`readdir`/
/// `renameat`/`linkat`/`unlinkat`/`fsync` on the held directory descriptor
/// (zero pathname re-opens and zero symlink traversal). Fails closed on
/// platforms without verified handle-relative `openat` constants.
pub(super) use pinned_dir::PinnedStateDir;

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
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
    use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::io::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};

    const O_RDONLY: c_int = 0;
    const O_WRONLY: c_int = 1;
    const O_RDWR: c_int = 2;

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    const F_DUPFD_CLOEXEC: c_int = 67;
    #[cfg(target_os = "freebsd")]
    const F_DUPFD_CLOEXEC: c_int = 17;
    #[cfg(target_os = "linux")]
    const F_DUPFD_CLOEXEC: c_int = 1030;

    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    const O_NONBLOCK: c_int = 0x0004;
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    const O_NOFOLLOW: c_int = 0x0100;
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    const O_CREAT: c_int = 0x0200;
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    const O_EXCL: c_int = 0x0800;
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    const O_DIRECTORY: c_int = 0x0010_0000;
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    const O_CLOEXEC: c_int = 0x0100_0000;

    #[cfg(target_os = "linux")]
    const O_CREAT: c_int = 0o100;
    #[cfg(target_os = "linux")]
    const O_EXCL: c_int = 0o200;
    #[cfg(target_os = "linux")]
    const O_NONBLOCK: c_int = 0o4000;
    #[cfg(target_os = "linux")]
    const O_CLOEXEC: c_int = 0o2_000_000;
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    const O_DIRECTORY: c_int = 0o40_000;
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    const O_NOFOLLOW: c_int = 0o100_000;
    #[cfg(all(target_os = "linux", not(target_arch = "aarch64")))]
    const O_DIRECTORY: c_int = 0o200_000;
    #[cfg(all(target_os = "linux", not(target_arch = "aarch64")))]
    const O_NOFOLLOW: c_int = 0o400_000;

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    #[repr(C)]
    struct Dirent {
        d_ino: u64,
        d_seekoff: u64,
        d_reclen: u16,
        d_namlen: u16,
        d_type: u8,
        d_name: [c_char; 1024],
    }

    #[cfg(target_os = "freebsd")]
    #[repr(C)]
    struct Dirent {
        d_fileno: u64,
        d_off: i64,
        d_reclen: u16,
        d_type: u8,
        d_pad0: u8,
        d_namlen: u16,
        d_pad1: u16,
        d_name: [c_char; 256],
    }

    #[cfg(target_os = "linux")]
    #[repr(C)]
    struct Dirent {
        d_ino: u64,
        d_off: i64,
        d_reclen: u16,
        d_type: u8,
        d_name: [c_char; 256],
    }

    extern "C" {
        fn open(path: *const c_char, oflag: c_int, ...) -> c_int;
        fn openat(dirfd: c_int, path: *const c_char, oflag: c_int, ...) -> c_int;
        fn mkdirat(dirfd: c_int, path: *const c_char, mode: c_uint) -> c_int;
        fn renameat(
            olddirfd: c_int,
            oldpath: *const c_char,
            newdirfd: c_int,
            newpath: *const c_char,
        ) -> c_int;
        fn linkat(
            olddirfd: c_int,
            oldpath: *const c_char,
            newdirfd: c_int,
            newpath: *const c_char,
            flags: c_int,
        ) -> c_int;
        fn unlinkat(dirfd: c_int, path: *const c_char, flags: c_int) -> c_int;
        fn fsync(fd: c_int) -> c_int;
        fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
        fn close(fd: c_int) -> c_int;

        #[cfg_attr(
            all(target_os = "macos", target_arch = "x86_64"),
            link_name = "fdopendir$INODE64"
        )]
        #[cfg_attr(
            all(target_os = "macos", target_arch = "x86"),
            link_name = "fdopendir$INODE64$UNIX2003"
        )]
        fn fdopendir(fd: c_int) -> *mut c_void;

        #[cfg_attr(
            all(target_os = "macos", any(target_arch = "x86", target_arch = "x86_64")),
            link_name = "readdir$INODE64"
        )]
        fn readdir(dirp: *mut c_void) -> *mut Dirent;

        #[cfg_attr(
            all(target_os = "macos", target_arch = "x86_64"),
            link_name = "rewinddir$INODE64"
        )]
        #[cfg_attr(
            all(target_os = "macos", target_arch = "x86"),
            link_name = "rewinddir$INODE64$UNIX2003"
        )]
        fn rewinddir(dirp: *mut c_void);

        #[cfg_attr(
            all(target_os = "macos", target_arch = "x86"),
            link_name = "closedir$UNIX2003"
        )]
        fn closedir(dirp: *mut c_void) -> c_int;

        #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
        fn __error() -> *mut c_int;
        #[cfg(target_os = "linux")]
        fn __errno_location() -> *mut c_int;
    }

    fn set_errno(value: c_int) {
        #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
        unsafe {
            *__error() = value;
        }
        #[cfg(target_os = "linux")]
        unsafe {
            *__errno_location() = value;
        }
    }

    fn c_component(name: &str) -> io::Result<CString> {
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

    #[derive(Debug)]
    pub(in super::super) struct PinnedStateDir {
        fd: OwnedFd,
    }

    impl PinnedStateDir {
        pub(in super::super) fn open_root(path: &Path) -> io::Result<Self> {
            let c_path = CString::new(path.as_os_str().as_bytes())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in state root"))?;
            let fd = unsafe {
                open(
                    c_path.as_ptr(),
                    O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC,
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

        pub(in super::super) fn open_subdir(&self, name: &str) -> io::Result<Self> {
            let c_name = c_component(name)?;
            let fd = unsafe {
                openat(
                    self.fd.as_raw_fd(),
                    c_name.as_ptr(),
                    O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC,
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

        pub(in super::super) fn open_or_create_subdir(&self, name: &str) -> io::Result<Self> {
            let c_name = c_component(name)?;
            let rc = unsafe { mkdirat(self.fd.as_raw_fd(), c_name.as_ptr(), 0o700) };
            if rc != 0 {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::AlreadyExists {
                    return Err(err);
                }
            }
            self.open_subdir(name)
        }

        pub(in super::super) fn open_lock(&self, name: &str) -> io::Result<File> {
            let c_name = c_component(name)?;
            let fd = unsafe {
                openat(
                    self.fd.as_raw_fd(),
                    c_name.as_ptr(),
                    O_RDWR | O_CREAT | O_NOFOLLOW | O_CLOEXEC,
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

        pub(in super::super) fn open_read(&self, name: &str) -> io::Result<File> {
            let c_name = c_component(name)?;
            let fd = unsafe {
                openat(
                    self.fd.as_raw_fd(),
                    c_name.as_ptr(),
                    O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC,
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

        /// Enumerate immediate child entry names directly from this pinned
        /// directory descriptor (`F_DUPFD_CLOEXEC` + `fdopendir` + `rewinddir`
        /// + `readdir`), never reopening by pathname.
        pub(in super::super) fn list_entry_names(&self) -> io::Result<Vec<String>> {
            let dup_fd = unsafe { fcntl(self.fd.as_raw_fd(), F_DUPFD_CLOEXEC, 0) };
            if dup_fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let dirp = unsafe { fdopendir(dup_fd) };
            if dirp.is_null() {
                let err = io::Error::last_os_error();
                unsafe {
                    close(dup_fd);
                }
                return Err(err);
            }
            struct DirGuard(*mut c_void);
            impl Drop for DirGuard {
                fn drop(&mut self) {
                    unsafe {
                        closedir(self.0);
                    }
                }
            }
            let _guard = DirGuard(dirp);
            // `dup_fd` shares the open file description offset with `self.fd`;
            // rewind so repeated scans always start at offset 0.
            unsafe {
                rewinddir(dirp);
            }
            let mut names = Vec::new();
            loop {
                set_errno(0);
                let entry = unsafe { readdir(dirp) };
                if entry.is_null() {
                    let err = io::Error::last_os_error();
                    if err.raw_os_error().unwrap_or(0) != 0 {
                        return Err(err);
                    }
                    break;
                }
                // SAFETY: `readdir` returns a valid `Dirent` whose `d_name` is
                // NUL-terminated until the next `readdir`/`closedir`.
                let bytes = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
                if bytes == b"." || bytes == b".." {
                    continue;
                }
                if let Ok(name) = std::str::from_utf8(bytes) {
                    names.push(name.to_owned());
                }
            }
            Ok(names)
        }

        fn create_new(&self, name: &str) -> io::Result<File> {
            let c_name = c_component(name)?;
            let fd = unsafe {
                openat(
                    self.fd.as_raw_fd(),
                    c_name.as_ptr(),
                    O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC,
                    0o600u32,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `fd` is a freshly opened owned descriptor >= 0.
            Ok(File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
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

        pub(in super::super) fn write_atomically(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
            let tmp = self.stage(name, bytes)?;
            let c_tmp = c_component(&tmp)?;
            let c_dst = c_component(name)?;
            let rc = unsafe {
                renameat(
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

        pub(in super::super) fn write_new(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
            let tmp = self.stage(name, bytes)?;
            let linked = self.link_new(&tmp, name);
            let _ = self.unlink(&tmp);
            linked?;
            self.sync();
            Ok(())
        }

        pub(in super::super) fn link_new(&self, from: &str, to: &str) -> io::Result<()> {
            let c_from = c_component(from)?;
            let c_to = c_component(to)?;
            let rc = unsafe {
                linkat(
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

        pub(in super::super) fn unlink(&self, name: &str) -> io::Result<()> {
            let c_name = c_component(name)?;
            let rc = unsafe { unlinkat(self.fd.as_raw_fd(), c_name.as_ptr(), 0) };
            if rc != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        pub(in super::super) fn entry_exists(&self, name: &str) -> bool {
            match self.open_read(name) {
                Ok(_) => true,
                Err(err) => err.kind() != io::ErrorKind::NotFound,
            }
        }

        pub(in super::super) fn sync(&self) {
            let _ = unsafe { fsync(self.fd.as_raw_fd()) };
        }
    }
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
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
