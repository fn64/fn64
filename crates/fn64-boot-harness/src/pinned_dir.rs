//! A folder held open for a whole session.
//!
//! Every step names a file in that very folder, so a folder that takes its
//! place at the same path is never touched. Files are never followed through a
//! link, and a write goes through a file of its own that only this write
//! publishes.
//!
//! Windows has no such steps in `std`, so there they go by path. The session's
//! open lock file keeps Windows from moving the folder.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Metadata};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(unix)]
use std::sync::Arc;

use fn64_runtime::pfs::{PFS_BANK_CAPACITY, PFS_MAX_BANKS};

/// The largest save file there is: a Controller Pak with every bank.
pub const MAX_FILE_BYTES: usize = PFS_BANK_CAPACITY * PFS_MAX_BANKS as usize;

/// What tells one file from another under the same name. `None` where that is
/// not known; the contents then decide alone.
#[derive(Clone, Copy, Debug)]
pub struct FileId(Option<(u64, u64)>);

impl FileId {
    pub const UNKNOWN: Self = Self(None);

    pub fn may_be(self, other: Self) -> bool {
        self.0
            .zip(other.0)
            .is_none_or(|(this, other)| this == other)
    }

    #[cfg(unix)]
    pub fn of(metadata: &Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self(Some((metadata.dev(), metadata.ino())))
    }

    #[cfg(not(unix))]
    pub fn of(_: &Metadata) -> Self {
        Self::UNKNOWN
    }
}

/// What a file is read for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    /// It is to be replaced, so a file the player made read-only, or that has a
    /// second name, is refused.
    Replace,
}

/// What a name stands for, without following it.
struct Entry {
    kind: EntryKind,
    id: FileId,
}

#[derive(PartialEq, Eq)]
enum EntryKind {
    File,
    Link,
    Other,
}

#[derive(Clone, Debug)]
pub struct PinnedDir {
    path: PathBuf,
    #[cfg(unix)]
    handle: Arc<File>,
}

impl PinnedDir {
    /// Where the folder was when it was opened, for messages.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The contents and metadata of a save file, or `None` if nothing at all
    /// has that name.
    pub fn read(&self, name: &OsStr, access: Access) -> io::Result<Option<(Vec<u8>, Metadata)>> {
        let Some(entry) = self.entry(name)? else {
            return Ok(None);
        };
        let refuse = |reason| Err(io::Error::new(io::ErrorKind::InvalidInput, reason));
        match entry.kind {
            EntryKind::File => {}
            EntryKind::Link => {
                return refuse("this is a link, and fn64 only uses the file itself");
            }
            EntryKind::Other => return refuse("this is not a regular file"),
        }
        let file = self.open_file(name, false)?;
        let metadata = file.metadata()?;
        if !FileId::of(&metadata).may_be(entry.id) {
            return Err(io::Error::other("this file was replaced as fn64 read it"));
        }
        if access == Access::Replace {
            if metadata.permissions().readonly() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "this file is read-only",
                ));
            }
            if name_count(&metadata) > 1 {
                return refuse(
                    "this file has a second name (a hard link), and a save would part the two",
                );
            }
            // The permission bits do not say everything.
            drop(self.open_file(name, true)?);
        }
        let mut bytes = Vec::new();
        file.take(MAX_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_FILE_BYTES {
            // Its first part must not pass for all of it.
            return refuse("this file is larger than any save file");
        }
        Ok(Some((bytes, metadata)))
    }

    /// An error if `name` finds a file listed under another name, as it does
    /// where upper and lower case are the same. That file is not fn64's.
    pub fn require_spelling(&self, name: &OsStr) -> io::Result<()> {
        if self.entry(name)?.is_none() || self.names()?.iter().any(|listed| listed == name) {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "a file whose name differs only in upper and lower case is in the way",
        ))
    }

    /// An error unless `name`, spelled so, is a save file with these `bytes`.
    pub fn require_holds(&self, name: &OsStr, bytes: &[u8]) -> io::Result<()> {
        self.require_spelling(name)?;
        match self.read(name, Access::Read)? {
            Some((found, _)) if found == bytes => Ok(()),
            _ => Err(io::Error::other(
                "another program changed the file that fn64 was about to replace",
            )),
        }
    }

    /// Write and sync `bytes` in a new file beside `target`, which stays as it
    /// is until the result is published.
    pub fn stage(
        &self,
        target: &OsStr,
        bytes: &[u8],
        permissions: Option<fs::Permissions>,
    ) -> io::Result<Staged> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let (name, mut file) = loop {
            let name = stage_name(
                target,
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            );
            match self.create_file(&name) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                created => break (name, created?),
            }
        };
        let mut staged = Staged {
            dir: self.clone(),
            name,
            id: FileId::UNKNOWN,
            settled: false,
        };
        staged.id = FileId::of(&file.metadata()?);
        file.write_all(bytes)?;
        if let Some(permissions) = permissions {
            file.set_permissions(permissions)?;
        }
        file.sync_all()?;
        Ok(staged)
    }

    /// Remove what interrupted writes to the targets `ours` accepts left here.
    /// The caller holds the lock that says no such write is running.
    pub fn remove_stages(&self, ours: impl Fn(&OsStr) -> bool) -> io::Result<()> {
        for name in self.names()? {
            let is_file = || {
                self.entry(&name)
                    .is_ok_and(|entry| entry.is_some_and(|entry| entry.kind == EntryKind::File))
            };
            if stage_target(&name).is_some_and(&ours) && is_file() {
                self.remove(&name)?;
            }
        }
        Ok(())
    }
}

/// A finished file that has no public name yet. Dropping it removes it.
pub struct Staged {
    dir: PinnedDir,
    name: OsString,
    id: FileId,
    /// It was published or kept, so dropping it leaves the file.
    settled: bool,
}

impl Staged {
    pub fn dir(&self) -> &PinnedDir {
        &self.dir
    }

    pub fn read(&self) -> io::Result<Vec<u8>> {
        let (bytes, metadata) = self
            .dir
            .read(&self.name, Access::Read)?
            .ok_or_else(not_ours)?;
        self.id
            .may_be(FileId::of(&metadata))
            .then_some(bytes)
            .ok_or_else(not_ours)
    }

    pub fn path(&self) -> PathBuf {
        self.dir.path.join(&self.name)
    }

    /// Become `target`, which held `expected` before this file was written. A
    /// file that has appeared, changed or gone since then stays as it is.
    pub fn publish(self, target: &OsStr, expected: Option<&[u8]>) -> io::Result<()> {
        let Some(expected) = expected else {
            return self.install(target);
        };
        self.dir.require_holds(target, expected)?;
        self.replace(target)
    }

    /// Take the public name `kept`, which must be free, until this file is
    /// published or discarded. Dropping it, or a crash, then leaves it there.
    pub fn keep_as(&mut self, kept: &OsStr) -> io::Result<()> {
        self.require_own()?;
        if !self.dir.rename_new(&self.name, kept)? {
            let _ = self.dir.remove(&self.name);
        }
        self.name = kept.to_owned();
        self.settled = true;
        Ok(())
    }

    /// Remove this file, even one that was kept.
    pub fn discard(mut self) {
        self.settled = false;
    }

    /// Become `target`, in place of what has that name.
    pub fn replace(mut self, target: &OsStr) -> io::Result<()> {
        self.require_own()?;
        self.dir.rename(&self.name, target)?;
        self.settled = true;
        Ok(())
    }

    /// Become `target`, or fail with `AlreadyExists` if anything has that name.
    pub fn install(mut self, target: &OsStr) -> io::Result<()> {
        self.require_own()?;
        self.settled = self.dir.rename_new(&self.name, target)?;
        Ok(())
    }

    fn is_own(&self) -> bool {
        self.dir.entry(&self.name).is_ok_and(|entry| {
            entry.is_some_and(|entry| entry.kind == EntryKind::File && self.id.may_be(entry.id))
        })
    }

    fn require_own(&self) -> io::Result<()> {
        self.is_own().then_some(()).ok_or_else(not_ours)
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if !self.settled && self.is_own() {
            let _ = self.dir.remove(&self.name);
        }
    }
}

fn not_ours() -> io::Error {
    io::Error::other("another program replaced the file fn64 was writing")
}

fn stage_name(target: &OsStr, pid: u32, serial: u64) -> OsString {
    let mut name = OsString::from(".");
    name.push(target);
    name.push(format!(".{pid}.{serial}.tmp"));
    name
}

/// The target of a name [`stage_name`] gives, and of no other.
fn stage_target(name: &OsStr) -> Option<&OsStr> {
    let mut parts = name
        .to_str()?
        .strip_prefix('.')?
        .strip_suffix(".tmp")?
        .rsplitn(3, '.');
    let serial = parts.next()?.parse().ok()?;
    let pid = parts.next()?.parse().ok()?;
    let target = OsStr::new(parts.next()?);
    (stage_name(target, pid, serial) == name).then_some(target)
}

#[cfg(unix)]
fn name_count(metadata: &Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::nlink(metadata)
}

/// Stable `std` does not count names here.
#[cfg(not(unix))]
fn name_count(_: &Metadata) -> u64 {
    1
}

#[cfg(unix)]
mod sys {
    use super::*;
    use rustix::fs::{
        mkdirat, openat, renameat, statat, unlinkat, AtFlags, Dir, FileType, Mode, OFlags, CWD,
    };
    use rustix::io::Errno;
    use std::os::unix::ffi::OsStrExt;

    impl PinnedDir {
        pub fn open(path: &Path) -> io::Result<Self> {
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
            let handle = openat(CWD, path, flags, Mode::empty())?;
            Ok(Self {
                path: path.to_owned(),
                handle: Arc::new(File::from(handle)),
            })
        }

        /// The folder `name` in this one, or `None` if nothing has that name.
        /// A link in its place is refused: it can lead anywhere.
        pub fn subdir(&self, name: &OsStr) -> io::Result<Option<Self>> {
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            match openat(&*self.handle, name, flags, Mode::empty()) {
                Ok(handle) => Ok(Some(Self {
                    path: self.path.join(name),
                    handle: Arc::new(File::from(handle)),
                })),
                Err(Errno::NOENT) => Ok(None),
                Err(Errno::LOOP | Errno::NOTDIR) => Err(not_a_folder()),
                Err(error) => Err(error.into()),
            }
        }

        pub fn create_subdir(&self, name: &OsStr) -> io::Result<()> {
            Ok(mkdirat(&*self.handle, name, Mode::from_raw_mode(0o777))?)
        }

        /// The file `name`, made empty if nothing has that name.
        pub fn open_or_create(&self, name: &OsStr) -> io::Result<File> {
            let flags = OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            self.open_with(name, flags)
        }

        pub(super) fn create_file(&self, name: &OsStr) -> io::Result<File> {
            let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW;
            self.open_with(name, flags | OFlags::CLOEXEC)
        }

        pub(super) fn open_file(&self, name: &OsStr, write: bool) -> io::Result<File> {
            let access = if write { OFlags::RDWR } else { OFlags::RDONLY };
            // Without NONBLOCK a pipe that takes the name now would hang fn64.
            let flags = access | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            self.open_with(name, flags)
        }

        fn open_with(&self, name: &OsStr, flags: OFlags) -> io::Result<File> {
            Ok(File::from(openat(
                &*self.handle,
                name,
                flags,
                Mode::from_raw_mode(0o666),
            )?))
        }

        /// The integer types differ between hosts; these are `MetadataExt`'s.
        #[allow(clippy::unnecessary_cast)]
        pub(super) fn entry(&self, name: &OsStr) -> io::Result<Option<Entry>> {
            let stat = match statat(&*self.handle, name, AtFlags::SYMLINK_NOFOLLOW) {
                Err(Errno::NOENT) => return Ok(None),
                stat => stat?,
            };
            Ok(Some(Entry {
                kind: match FileType::from_raw_mode(stat.st_mode) {
                    FileType::RegularFile => EntryKind::File,
                    FileType::Symlink => EntryKind::Link,
                    _ => EntryKind::Other,
                },
                id: FileId(Some((stat.st_dev as u64, stat.st_ino as u64))),
            }))
        }

        pub fn names(&self) -> io::Result<Vec<OsString>> {
            let mut names = Vec::new();
            for entry in Dir::read_from(&*self.handle)? {
                let entry = entry?;
                let name = entry.file_name().to_bytes();
                if name != b"." && name != b".." {
                    names.push(OsStr::from_bytes(name).to_owned());
                }
            }
            Ok(names)
        }

        pub fn remove(&self, name: &OsStr) -> io::Result<()> {
            Ok(unlinkat(&*self.handle, name, AtFlags::empty())?)
        }

        pub(super) fn rename(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
            Ok(renameat(&*self.handle, from, &*self.handle, to)?)
        }

        /// Rename unless `to` is taken. `true` means `from` is gone.
        pub(super) fn rename_new(&self, from: &OsStr, to: &OsStr) -> io::Result<bool> {
            #[cfg(any(target_vendor = "apple", target_os = "linux"))]
            {
                use rustix::fs::{renameat_with, RenameFlags};
                let renamed = renameat_with(
                    &*self.handle,
                    from,
                    &*self.handle,
                    to,
                    RenameFlags::NOREPLACE,
                );
                // Not every filesystem has this step.
                let missing = [Errno::NOTSUP, Errno::OPNOTSUPP, Errno::NOSYS, Errno::INVAL];
                match renamed {
                    Err(error) if missing.contains(&error) => {}
                    renamed => return Ok(renamed.map(|()| true)?),
                }
            }
            // A creator can take an observed-free name before renameat.
            // linkat checks and publishes together, relative to the pinned folder.
            rustix::fs::linkat(&*self.handle, from, &*self.handle, to, AtFlags::empty())?;
            Ok(self.remove(from).is_ok())
        }

        /// Make the names in this folder durable, where the filesystem can.
        pub fn sync(&self) -> io::Result<()> {
            match self.handle.sync_all() {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput
                    ) =>
                {
                    Ok(())
                }
                synced => synced,
            }
        }
    }
}

#[cfg(not(unix))]
mod sys {
    use super::*;
    use std::fs::OpenOptions;

    impl PinnedDir {
        pub fn open(path: &Path) -> io::Result<Self> {
            if !fs::metadata(path)?.is_dir() {
                return Err(not_a_folder());
            }
            Ok(Self {
                path: path.to_owned(),
            })
        }

        /// The folder `name` in this one, or `None` if nothing has that name.
        /// A link in its place is refused: it can lead anywhere.
        pub fn subdir(&self, name: &OsStr) -> io::Result<Option<Self>> {
            let path = self.path.join(name);
            match fs::symlink_metadata(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
                Ok(metadata) if metadata.is_dir() => Ok(Some(Self { path })),
                Ok(_) => Err(not_a_folder()),
            }
        }

        pub fn create_subdir(&self, name: &OsStr) -> io::Result<()> {
            fs::create_dir(self.path.join(name))
        }

        /// The file `name`, made empty if nothing has that name.
        pub fn open_or_create(&self, name: &OsStr) -> io::Result<File> {
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(self.path.join(name))
        }

        pub(super) fn create_file(&self, name: &OsStr) -> io::Result<File> {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(self.path.join(name))
        }

        pub(super) fn open_file(&self, name: &OsStr, write: bool) -> io::Result<File> {
            OpenOptions::new()
                .read(true)
                .write(write)
                .open(self.path.join(name))
        }

        pub(super) fn entry(&self, name: &OsStr) -> io::Result<Option<Entry>> {
            let metadata = match fs::symlink_metadata(self.path.join(name)) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                metadata => metadata?,
            };
            Ok(Some(Entry {
                kind: if metadata.is_symlink() {
                    EntryKind::Link
                } else if metadata.is_file() {
                    EntryKind::File
                } else {
                    EntryKind::Other
                },
                id: FileId::of(&metadata),
            }))
        }

        pub fn names(&self) -> io::Result<Vec<OsString>> {
            fs::read_dir(&self.path)?
                .map(|entry| Ok(entry?.file_name()))
                .collect()
        }

        pub fn remove(&self, name: &OsStr) -> io::Result<()> {
            fs::remove_file(self.path.join(name))
        }

        pub(super) fn rename(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
            fs::rename(self.path.join(from), self.path.join(to))
        }

        /// A creator can claim the destination after an absence check and
        /// before a replacing rename. Win32 MoveFileExW without REPLACE_EXISTING
        /// or COPY_ALLOWED checks and moves in one same-volume operation.
        #[cfg(windows)]
        pub(super) fn rename_new(&self, from: &OsStr, to: &OsStr) -> io::Result<bool> {
            use std::os::windows::ffi::OsStrExt;

            // SAFETY: The signature matches winbase.h (LPCWSTR, LPCWSTR, DWORD)
            // returning BOOL with the Windows system calling convention.
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
            }
            const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
            let wide = |name: &OsStr| -> io::Result<Vec<u16>> {
                let mut path: Vec<_> = self.path.join(name).as_os_str().encode_wide().collect();
                if path.contains(&0) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "NUL in save path",
                    ));
                }
                path.push(0);
                Ok(path)
            };
            let (from, to) = (wide(from)?, wide(to)?);
            // SAFETY: Both NUL-terminated UTF-16 buffers live through the
            // synchronous call, which only reads them and retains no pointers.
            if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(true)
        }

        #[cfg(not(windows))]
        pub(super) fn rename_new(&self, from: &OsStr, to: &OsStr) -> io::Result<bool> {
            fs::hard_link(self.path.join(from), self.path.join(to))?;
            Ok(self.remove(from).is_ok())
        }

        /// Windows cannot open a folder to sync it.
        pub fn sync(&self) -> io::Result<()> {
            Ok(())
        }
    }
}

fn not_a_folder() -> io::Error {
    io::Error::new(io::ErrorKind::NotADirectory, "this is not a folder")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listing(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn creator_between_staging_and_publication_keeps_the_whole_name() {
        let root = tempfile::tempdir().unwrap();
        let dir = PinnedDir::open(root.path()).unwrap();
        let name = OsStr::new("save");
        let staged = dir.stage(name, &[0x42; 32 * 1024], None).unwrap();
        assert!(dir.entry(name).unwrap().is_none());
        let winner = [0x73; 32 * 1024];
        std::thread::scope(|scope| {
            let (published, wait) = std::sync::mpsc::sync_channel(0);
            let waiting = scope.spawn(move || {
                wait.recv().unwrap();
                staged.publish(name, None)
            });
            let mut file = File::create_new(root.path().join(name)).unwrap();
            file.write_all(&winner).unwrap();
            file.sync_all().unwrap();
            drop(file);
            published.send(()).unwrap();
            let err = waiting.join().unwrap().unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        });
        assert_eq!(fs::read(root.path().join(name)).unwrap(), winner);
        assert_eq!(listing(root.path()), ["save"]);
    }

    #[cfg(windows)]
    #[test]
    fn denied_move_leaves_no_public_name_or_alias() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = tempfile::tempdir().unwrap();
        let dir = PinnedDir::open(root.path()).unwrap();
        let name = OsStr::new("save");
        let mut staged = dir.stage(name, b"complete", None).unwrap();
        // FILE_SHARE_READ permits copying or hard-linking but denies a move.
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(staged.path())
            .unwrap();
        assert!(staged.keep_as(name).is_err());
        assert!(!root.path().join(name).try_exists().unwrap());
        assert_eq!(staged.read().unwrap(), b"complete");
        drop(held);
        staged.install(name).unwrap();
        assert_eq!(listing(root.path()), ["save"]);
    }

    #[test]
    fn a_stage_is_published_whole_or_leaves_nothing() {
        let root = tempfile::tempdir().unwrap();
        let dir = PinnedDir::open(root.path()).unwrap();
        let name = OsStr::new("save");
        dir.stage(name, b"one", None)
            .unwrap()
            .install(name)
            .unwrap();
        assert_eq!(fs::read(root.path().join(name)).unwrap(), b"one");

        let second = dir.stage(name, b"two", None).unwrap();
        assert_eq!(second.read().unwrap(), b"two");
        let refused = second.install(name).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(root.path().join(name)).unwrap(), b"one");
        drop(dir.stage(name, b"three", None).unwrap());
        assert_eq!(listing(root.path()), ["save"]);

        dir.stage(name, b"four", None)
            .unwrap()
            .replace(name)
            .unwrap();
        assert_eq!(fs::read(root.path().join(name)).unwrap(), b"four");
        assert_eq!(listing(root.path()), ["save"]);
    }

    #[test]
    fn a_file_is_published_only_over_what_was_there_before() {
        let root = tempfile::tempdir().unwrap();
        let dir = PinnedDir::open(root.path()).unwrap();
        let name = OsStr::new("save");
        let path = root.path().join(name);
        let publish = |bytes: &[u8], expected: Option<&[u8]>| {
            let staged = dir.stage(name, bytes, None).unwrap();
            staged.publish(name, expected)
        };
        publish(b"one", None).unwrap();
        publish(b"two", Some(b"one")).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        for expected in [None, Some(&b"one"[..])] {
            assert!(publish(b"three", expected).is_err());
            assert_eq!(fs::read(&path).unwrap(), b"two");
        }
        fs::remove_file(&path).unwrap();
        assert!(publish(b"three", Some(b"two")).is_err());
        assert!(listing(root.path()).is_empty());

        // The same bytes under a name of the player's own.
        fs::write(root.path().join("SAVE"), b"two").unwrap();
        assert!(publish(b"three", Some(b"two")).is_err());
        assert_eq!(listing(root.path()), ["SAVE"]);
    }

    /// What changes past the limit cannot be seen, so nothing may rely on it.
    #[test]
    fn a_file_over_the_size_limit_is_never_read_in_part() {
        let root = tempfile::tempdir().unwrap();
        let dir = PinnedDir::open(root.path()).unwrap();
        let name = OsStr::new("save");
        let path = root.path().join(name);
        let mut theirs = vec![7; MAX_FILE_BYTES];
        fs::write(&path, &theirs).unwrap();
        let (whole, _) = dir.read(name, Access::Read).unwrap().unwrap();
        assert_eq!(whole.len(), MAX_FILE_BYTES);

        theirs.extend([7, 7]);
        let seen = theirs[..=MAX_FILE_BYTES].to_vec();
        *theirs.last_mut().unwrap() = 8;
        fs::write(&path, &theirs).unwrap();
        assert!(dir.read(name, Access::Read).is_err());
        let staged = dir.stage(name, b"ours", None).unwrap();
        assert!(staged.publish(name, Some(&seen)).is_err());
        assert!(fs::read(&path).unwrap() == theirs);
    }

    #[test]
    fn a_kept_file_stays_until_it_is_published_or_discarded() {
        let root = tempfile::tempdir().unwrap();
        let dir = PinnedDir::open(root.path()).unwrap();
        let (name, kept) = (OsStr::new("save"), OsStr::new("kept"));
        let keep = || {
            let mut staged = dir.stage(name, b"ours", None).unwrap();
            staged.keep_as(kept).map(|()| staged)
        };
        drop(keep().unwrap());
        dir.remove_stages(|_| true).unwrap();
        assert_eq!(fs::read(root.path().join(kept)).unwrap(), b"ours");
        let taken = keep().err().unwrap();
        assert_eq!(taken.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(listing(root.path()), ["kept"]);

        fs::remove_file(root.path().join(kept)).unwrap();
        keep().unwrap().discard();
        assert!(listing(root.path()).is_empty());
        keep().unwrap().publish(name, None).unwrap();
        assert_eq!(listing(root.path()), ["save"]);
    }

    /// A name may hold digits, so only the writer's own spelling counts.
    #[test]
    fn only_names_the_writer_gives_are_stages() {
        let target = |name| stage_target(OsStr::new(name)).and_then(OsStr::to_str);
        assert_eq!(target(".a.p1.mpk.12.3.tmp"), Some("a.p1.mpk"));
        for other in [
            ".a.mpk.012.3.tmp",
            ".a.mpk.12.+3.tmp",
            ".a.mpk.mine.3.tmp",
            ".a.mpk.99999999999.3.tmp",
            "a.mpk.12.3.tmp",
            ".a.mpk.12.3.tmp.bak",
            ".12.3.tmp",
        ] {
            assert_eq!(target(other), None, "{other}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_takes_the_path_is_never_touched() {
        let root = tempfile::tempdir().unwrap();
        let (path, aside) = (root.path().join("saves"), root.path().join("aside"));
        let name = OsStr::new("save");
        fs::create_dir(&path).unwrap();
        fs::write(path.join(name), b"ours").unwrap();
        let dir = PinnedDir::open(&path).unwrap();
        let staged = dir.stage(name, b"next", None).unwrap();
        fs::rename(&path, &aside).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join(name), b"theirs").unwrap();

        assert_eq!(dir.read(name, Access::Replace).unwrap().unwrap().0, b"ours");
        staged.replace(name).unwrap();
        dir.sync().unwrap();
        assert_eq!(fs::read(aside.join(name)).unwrap(), b"next");
        dir.remove(name).unwrap();
        assert!(dir.names().unwrap().is_empty());
        assert_eq!(fs::read(path.join(name)).unwrap(), b"theirs");
        assert_eq!(listing(&path), ["save"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_stage_another_program_replaced_is_neither_published_nor_removed() {
        let root = tempfile::tempdir().unwrap();
        let dir = PinnedDir::open(root.path()).unwrap();
        let name = OsStr::new("save");
        let staged = dir.stage(name, b"ours", None).unwrap();
        let stage = root.path().join(&staged.name);
        let kept = root.path().join("kept");
        fs::rename(&stage, &kept).unwrap();
        fs::write(&stage, b"theirs").unwrap();
        assert!(staged.read().is_err());
        assert!(staged.replace(name).is_err());
        assert_eq!(fs::read(&stage).unwrap(), b"theirs");
        assert!(!root.path().join(name).exists());
    }
}
