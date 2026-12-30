//! The cartridge save of a running game, stored in the player's `.sav` file.
//!
//! That file is never replaced: fn64 creates it if there is none, and after
//! that writes only what the game changed, in place. What the disk refuses
//! stays in memory, where the game goes on reading it, until a later write or
//! flush stores it. So a full disk or a locked folder costs the player nothing
//! while the game runs, and the flush before the game ends says whether
//! anything would be lost: see [`crate::save_file::CartridgeWatch`].
//!
//! [`crate::save_lock`] keeps other windows of fn64 out. Against another program
//! that changes the save during play, `expected` is only a best effort.

use fn64_boot_harness::pinned_dir::PinnedDir;
use fn64_runtime::SaveStorage;
use std::cell::{Cell, RefCell};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::save_file::sync_dir;

/// The save file as [`CartridgeFile`] uses it. A file that is not there is
/// [`io::ErrorKind::NotFound`], one of another size `InvalidData`.
trait Disk {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> io::Result<()>;
    /// Change a part of the file, which is there already. Returns what that
    /// part held before.
    fn write_at(&self, offset: usize, data: &[u8]) -> Result<Vec<u8>, Refused>;
    fn sync(&self) -> io::Result<()>;
    /// Make the file, which is [`io::ErrorKind::AlreadyExists`] if there is
    /// anything at its path.
    fn create(&self, bytes: &[u8]) -> io::Result<()>;
}

/// A write that failed.
struct Refused {
    error: io::Error,
    /// What that part of the file should hold now, if the disk took any of it.
    left: Option<Vec<u8>>,
}

impl From<io::Error> for Refused {
    fn from(error: io::Error) -> Self {
        Self { error, left: None }
    }
}

/// Opens the file each time: another window with the same game may have made
/// it, or something may have moved it, and a write to the old one would be lost
/// without an error.
/// Pinned directory handle for an isolated mod-profile child `saves/` folder.
///
/// Every save file and `.lock` open/create/unlink/fsync executes through
/// `openat`/`unlinkat`/`fsync` on this held directory descriptor (never
/// reopening validated pathnames). Fails closed on non-Unix platforms where
/// handle-relative `openat` confinement cannot be established.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
pub(crate) struct ConfinedSavesDir {
    #[cfg(unix)]
    dir_fd: std::os::unix::io::OwnedFd,
}

#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
impl ConfinedSavesDir {
    #[cfg(unix)]
    fn c_name(name: &str) -> io::Result<std::ffi::CString> {
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\0')
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid confined filename",
            ));
        }
        std::ffi::CString::new(name)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in filename"))
    }

    /// Open an existing regular save file for read/write strictly via
    /// `openat(..., O_RDWR | O_NOFOLLOW | O_CLOEXEC)` and verify `fstat`.
    pub(crate) fn open_existing_rw(&self, name: &str) -> io::Result<File> {
        #[cfg(unix)]
        {
            use std::os::unix::io::{AsRawFd as _, FromRawFd as _, OwnedFd};
            let c_name = Self::c_name(name)?;
            let fd = unsafe {
                libc::openat(
                    self.dir_fd.as_raw_fd(),
                    c_name.as_ptr(),
                    libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC,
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
                    "confined save handle is not a regular file",
                ));
            }
            Ok(file)
        }
        #[cfg(not(unix))]
        {
            let _ = name;
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "pinned handle-relative save confinement is unavailable on this platform",
            ))
        }
    }

    /// Atomically create a new regular save file via
    /// `openat(..., O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0o600)`.
    pub(crate) fn create_new_rw(&self, name: &str) -> io::Result<File> {
        #[cfg(unix)]
        {
            use std::os::unix::io::{AsRawFd as _, FromRawFd as _, OwnedFd};
            let c_name = Self::c_name(name)?;
            let fd = unsafe {
                libc::openat(
                    self.dir_fd.as_raw_fd(),
                    c_name.as_ptr(),
                    libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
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
                "pinned handle-relative save confinement is unavailable on this platform",
            ))
        }
    }

    /// Open or create a `.lock` file strictly inside this pinned directory via
    /// `openat(..., O_RDWR | O_CREAT | O_NOFOLLOW | O_CLOEXEC, 0o600)`.
    pub(crate) fn open_or_create_lock(&self, name: &str) -> io::Result<File> {
        #[cfg(unix)]
        {
            use std::os::unix::io::{AsRawFd as _, FromRawFd as _, OwnedFd};
            let c_name = Self::c_name(name)?;
            let fd = unsafe {
                libc::openat(
                    self.dir_fd.as_raw_fd(),
                    c_name.as_ptr(),
                    libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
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
                    "confined lock handle is not a regular file",
                ));
            }
            Ok(file)
        }
        #[cfg(not(unix))]
        {
            let _ = name;
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "pinned handle-relative lock confinement is unavailable on this platform",
            ))
        }
    }

    pub(crate) fn unlink(&self, name: &str) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd as _;
            let c_name = Self::c_name(name)?;
            let rc = unsafe { libc::unlinkat(self.dir_fd.as_raw_fd(), c_name.as_ptr(), 0) };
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

    pub(crate) fn sync(&self) {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd as _;
            let _ = unsafe { libc::fsync(self.dir_fd.as_raw_fd()) };
        }
    }
}

/// Opens the pinned parent directory handle for `path` strictly within
/// `confined_root` via `open`/`openat(O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)`
/// without creating any missing directory or following any symlink.
///
/// Accepts `path` rooted at either `confined_root` (including relative
/// `--profile-dir` paths) or its canonicalized absolute path (such as
/// `SaveLock::save()`), returning `(pinned_parent_dir, file_name, canonical_save_path)`.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
pub(crate) fn open_confined_saves_dir(
    confined_root: &Path,
    path: &Path,
) -> io::Result<(ConfinedSavesDir, String, PathBuf)> {
    #[cfg(not(unix))]
    {
        let _ = (confined_root, path);
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "pinned handle-relative save confinement is unavailable on this platform",
        ))
    }
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::io::{AsRawFd as _, FromRawFd as _, OwnedFd};

        let c_root = CString::new(confined_root.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in confined root"))?;
        let root_fd = unsafe {
            libc::open(
                c_root.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if root_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `root_fd` is a freshly opened owned descriptor >= 0.
        let mut dir_fd = unsafe { OwnedFd::from_raw_fd(root_fd) };

        let canonical_root = fs::canonicalize(confined_root)?;
        let rel = path
            .strip_prefix(confined_root)
            .or_else(|_| path.strip_prefix(&canonical_root))
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "save path is outside its confined child profile root",
                )
            })?;

        let mut comps: Vec<String> = Vec::new();
        for comp in rel.components() {
            match comp {
                std::path::Component::Normal(s) => {
                    let s = s.to_str().ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidInput, "non-UTF-8 path component")
                    })?;
                    comps.push(s.to_owned());
                }
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "confined save path contains non-normal component",
                    ));
                }
            }
        }
        if comps.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "confined save path missing filename",
            ));
        }

        let file_name = comps.pop().expect("non-empty comps");
        let mut canonical_path = canonical_root.clone();
        for comp in &comps {
            let c_comp = ConfinedSavesDir::c_name(comp)?;
            let next_fd = unsafe {
                libc::openat(
                    dir_fd.as_raw_fd(),
                    c_comp.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if next_fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `next_fd` is a freshly opened owned descriptor >= 0.
            dir_fd = unsafe { OwnedFd::from_raw_fd(next_fd) };
            canonical_path.push(comp);
        }
        canonical_path.push(&file_name);

        // If the target save file already exists inside the pinned directory,
        // confirm via `fstatat(..., AT_SYMLINK_NOFOLLOW)` that it is a regular
        // non-symlink file.
        let c_file = ConfinedSavesDir::c_name(&file_name)?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::fstatat(
                dir_fd.as_raw_fd(),
                c_file.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc == 0 {
            let kind = st.st_mode & libc::S_IFMT;
            if kind != libc::S_IFREG {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "confined save entry is a symlink or non-regular file",
                ));
            }
        } else {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::NotFound {
                return Err(err);
            }
        }

        if !canonical_path.starts_with(&canonical_root) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "resolved confined save path escapes child profile root",
            ));
        }
        Ok((ConfinedSavesDir { dir_fd }, file_name, canonical_path))
    }
}

struct SaveFile {
    /// Without any link in it: see [`destination`].
    path: PathBuf,
    len: usize,
    /// When `Some`, every open/create/unlink/sync operates through this pinned
    /// child `saves/` directory fd via `openat`/`unlinkat`/`fsync`.
    #[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
    confined: Option<(Rc<ConfinedSavesDir>, String)>,
}

/// Where a save at `path` really is, or would be made. Only its own folder is
/// created. A link to a folder that is not there is an error: the disk that
/// holds the player's save may not be connected.
pub fn destination(path: &Path) -> io::Result<PathBuf> {
    fs::create_dir_all(folder(path))?;
    follow(path)
}

/// [`destination`], but nothing is created.
pub fn follow(path: &Path) -> io::Result<PathBuf> {
    match fs::canonicalize(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        found => return found,
    }
    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let folder = fs::canonicalize(folder(path))?;
    match fs::read_link(folder.join(name)) {
        Ok(target) => follow(&folder.join(target)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(folder.join(name)),
        Err(error) => Err(error),
    }
}

fn folder(path: &Path) -> &Path {
    path.parent()
        .filter(|folder| !folder.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// `path` had no link in it when the game started.
fn still_leads_here(path: &Path) -> io::Result<()> {
    if fs::canonicalize(path)? == path {
        return Ok(());
    }
    Err(io::Error::other(
        "the save file's path leads to another place than when the game started",
    ))
}

impl SaveFile {
    fn open(&self) -> io::Result<File> {
        #[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
        let file = if let Some((dir, name)) = &self.confined {
            dir.open_existing_rw(name)?
        } else {
            let file = OpenOptions::new().read(true).write(true).open(&self.path)?;
            // After opening, so that it holds for the file that was opened.
            still_leads_here(&self.path)?;
            file
        };
        #[cfg(not(any(test, all(fn64_runtime_rom, not(fn64_game_linked)))))]
        let file = {
            let file = OpenOptions::new().read(true).write(true).open(&self.path)?;
            still_leads_here(&self.path)?;
            file
        };
        let meta = file.metadata()?;
        if !meta.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "save handle is not a regular file",
            ));
        }
        let held = meta.len();
        if held != self.len as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the save file holds {held} bytes, not {}", self.len),
            ));
        }
        Ok(file)
    }
}

fn read_part(file: &mut File, offset: usize, buf: &mut [u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(offset as u64))?;
    file.read_exact(buf)
}

fn write_part(file: &mut File, offset: usize, data: &[u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(offset as u64))?;
    file.write_all(data)
}

impl Disk for SaveFile {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> io::Result<()> {
        read_part(&mut self.open()?, offset, buf)
    }

    fn write_at(&self, offset: usize, data: &[u8]) -> Result<Vec<u8>, Refused> {
        let (mut file, mut before) = (self.open()?, vec![0; data.len()]);
        read_part(&mut file, offset, &mut before)?;
        let Err(error) = write_part(&mut file, offset, data) else {
            return Ok(before);
        };
        // The position moves with every byte that the disk takes.
        if file.stream_position().is_ok_and(|at| at == offset as u64) {
            return Err(error.into());
        }
        let _ = write_part(&mut file, offset, &before);
        let mut held = vec![0; data.len()];
        let left = match read_part(&mut file, offset, &mut held) {
            Ok(()) => held,
            // If the old bytes are not back, a retry takes it for a conflict.
            Err(_) => before,
        };
        Err(Refused {
            error,
            left: Some(left),
        })
    }

    fn sync(&self) -> io::Result<()> {
        self.open()?.sync_data()
    }

    fn create(&self, bytes: &[u8]) -> io::Result<()> {
        #[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
        if let Some((dir, name)) = &self.confined {
            let mut file = dir.create_new_rw(name)?;
            if let Err(error) = file.write_all(bytes) {
                let written_len = file.metadata().map(|m| m.len()).unwrap_or(0);
                drop(file);
                if written_len < self.len as u64 {
                    let _ = dir.unlink(name);
                }
                return Err(error);
            }
            file.sync_all()?;
            dir.sync();
            return Ok(());
        }
        still_leads_here(folder(&self.path))?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&self.path)?;
        if let Err(error) = file.write_all(bytes) {
            drop(file);
            // No window has stored anything in a file that is too short.
            if fs::symlink_metadata(&self.path)?.len() < self.len as u64 {
                fs::remove_file(&self.path)?;
            }
            return Err(error);
        }
        sync_dir(folder(&self.path));
        Ok(())
    }
}

const HISTORY: usize = 5;

pub(crate) fn verified_copy(dir: &PinnedDir, name: &OsStr, bytes: &[u8]) -> io::Result<()> {
    let staged = dir.stage(name, bytes, None)?;
    if staged.read()? != bytes {
        return Err(io::Error::other("save copy failed verification"));
    }
    staged.install(name)?;
    dir.sync()?;
    dir.require_holds(name, bytes)
}

#[derive(Clone)]
enum Copies {
    Profile(PathBuf),
    #[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
    Confined(Rc<ConfinedSavesDir>, PathBuf),
}

impl Copies {
    fn path(&self) -> &Path {
        match self {
            Self::Profile(path) => path,
            #[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
            Self::Confined(_, path) => path,
        }
    }

    fn keep_start(&self, image: &[u8]) -> io::Result<()> {
        let history = match self {
            Self::Profile(path) => {
                let parent = PinnedDir::open(folder(path))?;
                let name = history_folder(path);
                let dir = match parent.subdir(&name)? {
                    Some(dir) => dir,
                    None => {
                        parent.create_subdir(&name)?;
                        parent.sync()?;
                        parent.subdir(&name)?.ok_or(io::ErrorKind::NotFound)?
                    }
                };
                History::Directory(dir)
            }
            #[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
            Self::Confined(dir, path) => History::Confined(dir.clone(), path.clone()),
        };
        history.keep(image)
    }

    fn rescue(&self, bytes: &[u8]) -> io::Result<PathBuf> {
        let path = self.path();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let name = format!(
            "{}.unsaved-{now}.sav",
            path.file_stem().unwrap().to_string_lossy()
        );
        #[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
        if let Self::Confined(dir, _) = self {
            dir.verified_copy(&name, bytes)?;
            return Ok(path.with_file_name(name));
        }
        let mut errors = Vec::new();
        for root in [
            folder(path).with_file_name("recovered"),
            std::env::temp_dir().join("fn64-recovered"),
        ] {
            let create = || -> io::Result<()> {
                match fs::create_dir(&root) {
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    result => result?,
                }
                if !fs::symlink_metadata(&root)?.is_dir() {
                    return Err(io::Error::other("invalid recovery directory"));
                }
                verified_copy(&PinnedDir::open(&root)?, OsStr::new(&name), bytes)
            };
            match create() {
                Ok(()) => return Ok(root.join(name)),
                Err(error) => errors.push(format!("{}: {error}", root.display())),
            }
        }
        Err(io::Error::other(errors.join(", ")))
    }
}

fn history_folder(path: &Path) -> std::ffi::OsString {
    let mut name = path.file_name().unwrap().to_owned();
    name.push(".copies");
    name
}

#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
impl ConfinedSavesDir {
    fn verified_copy(&self, name: &str, image: &[u8]) -> io::Result<()> {
        let mut file = self.create_new_rw(name)?;
        file.write_all(image)?;
        file.sync_all()?;
        self.sync();
        let mut check = Vec::new();
        self.open_existing_rw(name)?
            .take(image.len() as u64 + 1)
            .read_to_end(&mut check)?;
        if check != image {
            return Err(io::Error::other("save copy failed verification"));
        }
        Ok(())
    }
}

enum History {
    Directory(PinnedDir),
    #[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
    Confined(Rc<ConfinedSavesDir>, PathBuf),
}

impl History {
    fn read(&self, name: &str) -> io::Result<Option<(Vec<u8>, fs::Metadata)>> {
        match self {
            Self::Directory(dir) => dir.read(
                OsStr::new(name),
                fn64_boot_harness::pinned_dir::Access::Read,
            ),
            #[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
            Self::Confined(dir, _) => {
                let file = match dir.open_existing_rw(name) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                    result => result?,
                };
                let meta = file.metadata()?;
                let mut bytes = Vec::new();
                file.take(fn64_runtime::SaveType::FlashRam.byte_len() as u64 + 1)
                    .read_to_end(&mut bytes)?;
                Ok(Some((bytes, meta)))
            }
        }
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        match self {
            Self::Directory(dir) => dir.remove(OsStr::new(name)),
            #[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
            Self::Confined(dir, _) => dir.unlink(name),
        }
    }

    // One spare name lets us verify a new copy before removing the oldest.
    fn keep(&self, image: &[u8]) -> io::Result<()> {
        let mut free = None;
        let mut history = Vec::new();
        for index in 0..=HISTORY {
            let name = format!("session-{index}.bak");
            #[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
            let name = match self {
                Self::Directory(_) => name,
                Self::Confined(_, path) => {
                    format!("{}.{name}", path.file_name().unwrap().to_string_lossy())
                }
            };
            let Some((bytes, meta)) = self.read(&name)? else {
                free = Some(name);
                continue;
            };
            if bytes.len() != image.len() {
                return Err(io::Error::other("unexpected save history size"));
            }
            history.push((meta.modified()?, name, bytes));
        }
        history.sort_by_key(|entry| entry.0);
        if history.len() > HISTORY {
            let (_, name, _) = history.remove(0);
            self.remove(&name)?;
            free = Some(name);
        }
        if history.last().is_some_and(|(_, _, bytes)| bytes == image) {
            return Ok(());
        }
        let name = free.expect("one spare name");
        match self {
            Self::Directory(dir) => verified_copy(dir, OsStr::new(&name), image)?,
            #[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
            Self::Confined(dir, _) => dir.verified_copy(&name, image)?,
        }
        if history.len() == HISTORY {
            self.remove(&history[0].1)?;
        }
        Ok(())
    }
}

#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
pub fn history_count(path: &Path) -> io::Result<usize> {
    if !folder(path).try_exists()? {
        return Ok(0);
    }
    let Some(dir) = PinnedDir::open(folder(path))?.subdir(&history_folder(path))? else {
        return Ok(0);
    };
    let history = History::Directory(dir);
    let mut count = 0;
    for index in 0..=HISTORY {
        count += usize::from(history.read(&format!("session-{index}.bak"))?.is_some());
    }
    Ok(count)
}

/// The ABI owns the live device. Teardown needs the same bytes even on
/// linked builds that have no save-state API.
#[derive(Clone)]
pub struct MountedCartridge {
    storage: Rc<RefCell<dyn SaveStorage>>,
    volatile: Option<Rc<Cell<bool>>>,
    copies: Copies,
}

impl MountedCartridge {
    pub fn file(file: CartridgeFile) -> Self {
        let copies = file.copies.clone().expect("mounted file has a destination");
        Self {
            storage: Rc::new(RefCell::new(file)),
            volatile: None,
            copies,
        }
    }

    pub fn volatile(
        save: crate::save_file::VolatileSave,
        used: Rc<Cell<bool>>,
        path: PathBuf,
    ) -> Self {
        Self {
            storage: Rc::new(RefCell::new(save)),
            volatile: Some(used),
            copies: Copies::Profile(path),
        }
    }

    pub fn flush_or_rescue(&self) -> Result<(), String> {
        let mut storage = self.storage.borrow_mut();
        let error = match storage.flush() {
            Err(error) => error,
            Ok(()) if self.volatile.as_ref().is_some_and(|used| used.get()) => {
                io::Error::other("cartridge save is only in memory")
            }
            Ok(()) => return Ok(()),
        };
        Err(match self.copies.rescue(&storage.snapshot_bytes()) {
            Ok(path) => format!("{error}. Recovery copy saved to {}", path.display()),
            Err(second) => format!("{error}. Recovery copy failed: {second}"),
        })
    }
}

impl SaveStorage for MountedCartridge {
    fn len(&self) -> usize {
        self.storage.borrow().len()
    }
    fn read_into(&mut self, offset: usize, buf: &mut [u8]) {
        self.storage.borrow_mut().read_into(offset, buf);
    }
    fn snapshot_bytes(&mut self) -> Vec<u8> {
        self.storage.borrow_mut().snapshot_bytes()
    }
    fn write_from(&mut self, offset: usize, data: &[u8]) {
        self.storage.borrow_mut().write_from(offset, data);
    }
    fn flush(&mut self) -> io::Result<()> {
        self.storage.borrow_mut().flush()
    }
}

/// Where a byte of the save is.
#[derive(Clone, Copy, PartialEq)]
enum Stored {
    /// In the file, as far as this session knows.
    Durably,
    /// In the file, which has to be synced yet.
    Unsynced,
    /// Only in memory: the disk refused it, or failed to sync it.
    No,
}

/// The save device's type may only be a guess, for a ROM supplied at runtime.
/// So the file appears on the first guest write: a wrong guess the game never
/// writes through leaves nothing behind to conflict with the right device
/// later. An existing file of another device's size is refused.
pub struct CartridgeFile {
    disk: Box<dyn Disk>,
    copies: Option<Copies>,
    /// What the chip holds, as far as this session knows.
    image: Vec<u8>,
    stored: Vec<Stored>,
    /// What the file should hold as far as this session knows. A retry writes
    /// only over exactly this.
    expected: Vec<u8>,
    /// Whether any byte is only in memory.
    behind: Rc<Cell<bool>>,
    /// Whether the last retry found something else than expected.
    contested: bool,
}

impl CartridgeFile {
    pub fn open(path: &Path, save_type: fn64_runtime::SaveType) -> io::Result<Self> {
        let len = save_type.byte_len();
        let disk = SaveFile {
            path: destination(path)?,
            len,
            #[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
            confined: None,
        };
        Self::open_with_disk(disk, save_type)
    }

    /// Open a cartridge save strictly confined inside `confined_root` through
    /// a pinned `saves/` directory handle (`openat` with `O_NOFOLLOW` on Unix;
    /// fails closed on non-Unix). Accepts both relative and canonicalized paths.
    #[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
    pub fn open_confined(
        confined_root: &Path,
        path: &Path,
        save_type: fn64_runtime::SaveType,
    ) -> io::Result<Self> {
        let len = save_type.byte_len();
        let (dir, name, canonical_path) = open_confined_saves_dir(confined_root, path)?;
        let disk = SaveFile {
            path: canonical_path,
            len,
            confined: Some((Rc::new(dir), name)),
        };
        Self::open_with_disk(disk, save_type)
    }

    fn open_with_disk(disk: SaveFile, save_type: fn64_runtime::SaveType) -> io::Result<Self> {
        let len = disk.len;
        let copies = Copies::Profile(disk.path.clone());
        #[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
        let copies = match &disk.confined {
            Some((dir, _)) => Copies::Confined(dir.clone(), disk.path.clone()),
            None => copies,
        };
        let image = match crate::save_file::mounted_image(disk.open(), save_type)? {
            Some(image) => {
                if let Err(error) = copies.keep_start(&image) {
                    eprintln!(
                        "[fn64-shell] WARNING: cannot back up {}: {error}",
                        disk.path.display()
                    );
                }
                image
            }
            None => vec![0xff; len],
        };
        let mut save = Self::new(Box::new(disk), image);
        save.copies = Some(copies);
        Ok(save)
    }

    fn new(disk: Box<dyn Disk>, image: Vec<u8>) -> Self {
        Self {
            disk,
            copies: None,
            stored: vec![Stored::Durably; image.len()],
            expected: image.clone(),
            image,
            behind: Rc::default(),
            contested: false,
        }
    }

    /// `true` while the game has stored something that the file does not hold.
    pub fn behind(&self) -> Rc<Cell<bool>> {
        self.behind.clone()
    }

    fn expect(&mut self, offset: usize, bytes: &[u8]) {
        self.expected[offset..offset + bytes.len()].copy_from_slice(bytes);
    }

    /// Returns what the file held there before.
    fn write_part(&mut self, offset: usize, data: &[u8]) -> io::Result<Vec<u8>> {
        match self.disk.write_at(offset, data) {
            Ok(before) => {
                self.expect(offset, data);
                Ok(before)
            }
            Err(Refused { error, left }) => {
                if let Some(left) = left {
                    self.expect(offset, &left);
                }
                Err(error)
            }
        }
    }

    fn put(&mut self, offset: usize, data: &[u8]) -> io::Result<Vec<u8>> {
        let before = self.write_part(offset, data)?;
        let range = offset..offset + data.len();
        self.image[range.clone()].copy_from_slice(data);
        self.stored[range].fill(Stored::Unsynced);
        Ok(before)
    }

    fn create(&mut self, image: Vec<u8>) -> io::Result<()> {
        self.disk.create(&image)?;
        self.expect(0, &image);
        self.image = image;
        self.stored.fill(Stored::Unsynced);
        self.sync()
    }

    fn sync(&mut self) -> io::Result<()> {
        if !self.stored.contains(&Stored::Unsynced) {
            return Ok(());
        }
        let synced = self.disk.sync();
        let now = match synced {
            Ok(()) => Stored::Durably,
            // The next sync can succeed although these bytes are gone, so they
            // have to be written again.
            Err(_) => Stored::No,
        };
        for stored in &mut self.stored {
            if *stored == Stored::Unsynced {
                *stored = now;
            }
        }
        if let Err(error) = &synced {
            eprintln!("[fn64-shell] ERROR: syncing the cartridge save failed: {error}");
            self.behind.set(true);
        }
        synced
    }

    /// Store what is only in memory, all of it or nothing. If the file holds
    /// anything else there than expected, it counts as another window's save:
    /// the file keeps that, and this game keeps its own until it ends. If the
    /// game itself writes there again, that reaches the file at the next flush.
    fn catch_up(&mut self) -> io::Result<()> {
        self.contested = false;
        if !self.behind.get() {
            return Ok(());
        }
        let mut file = vec![0; self.image.len()];
        match self.disk.read_at(0, &mut file) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match self.create(self.image.clone()) {
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        self.disk.read_at(0, &mut file)?;
                    }
                    created => {
                        created?;
                        self.behind.set(false);
                        return Ok(());
                    }
                }
            }
            read => read?,
        }
        self.contested = (0..file.len())
            .any(|at| self.stored[at] == Stored::No && self.expected[at] != file[at]);
        if self.contested {
            return Err(io::Error::other(
                "the save file holds something else there than this game left in it",
            ));
        }
        let mut written = Vec::new();
        while let Some(range) = self.first_refused() {
            match self.put(range.start, &self.image[range.clone()].to_vec()) {
                Ok(before) => written.push((range, before)),
                Err(error) => {
                    self.undo(written);
                    return Err(error);
                }
            }
        }
        self.sync()?;
        self.behind.set(false);
        Ok(())
    }

    /// Half of a save can be worth less than the one from before.
    fn undo(&mut self, written: Vec<(Range<usize>, Vec<u8>)>) {
        for (range, before) in written.into_iter().rev() {
            if let Err(error) = self.write_part(range.start, &before) {
                eprintln!("[fn64-shell] ERROR: the cartridge save is half stored: {error}");
            }
            self.stored[range].fill(Stored::No);
        }
    }

    fn first_refused(&self) -> Option<Range<usize>> {
        let refused = |stored: &Stored| *stored == Stored::No;
        let start = self.stored.iter().position(refused)?;
        let len = self.stored[start..]
            .iter()
            .take_while(|stored| refused(stored));
        Some(start..start + len.count())
    }

    fn store(&mut self, offset: usize, data: &[u8]) -> io::Result<()> {
        self.catch_up()?;
        match self.put(offset, data) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            put => return put.map(drop),
        }
        let mut image = self.image.clone();
        image[offset..offset + data.len()].copy_from_slice(data);
        match self.create(image) {
            // Another window was first, and may have stored more than this.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                self.put(offset, data).map(drop)
            }
            created => created,
        }
    }
}

impl fn64_runtime::SaveStorage for CartridgeFile {
    fn len(&self) -> usize {
        self.image.len()
    }

    fn read_into(&mut self, offset: usize, buf: &mut [u8]) {
        buf.copy_from_slice(&self.image[offset..][..buf.len()]);
    }

    fn snapshot_bytes(&mut self) -> Vec<u8> {
        self.image.clone()
    }

    fn write_from(&mut self, offset: usize, data: &[u8]) {
        let Err(error) = self.store(offset, data) else {
            return;
        };
        let range = offset..offset + data.len();
        if self.contested {
            // The game has decided: this is newer than what is there now.
            let mut held = vec![0; data.len()];
            if self.disk.read_at(offset, &mut held).is_ok() {
                self.expect(offset, &held);
            }
        }
        self.image[range.clone()].copy_from_slice(data);
        self.stored[range].fill(Stored::No);
        if !self.behind.replace(true) {
            eprintln!("[fn64-shell] ERROR: the cartridge save is only in memory: {error}");
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.catch_up()?;
        self.sync()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_runtime::SaveType;
    use std::cell::RefCell;

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Step {
        Read,
        Write,
        Sync,
        Create,
    }

    /// A disk on which each step can fail.
    #[derive(Clone, Default)]
    struct Fake {
        file: Rc<RefCell<Option<Vec<u8>>>>,
        fails: Rc<RefCell<Vec<Step>>>,
        steps: Rc<RefCell<Vec<Step>>>,
        /// After so many more writes each one fails.
        writes_left: Rc<Cell<Option<usize>>>,
        /// A write that fails leaves its first byte, and the file can be read
        /// after that or not.
        torn: Rc<Cell<Option<bool>>>,
    }

    impl Fake {
        fn step(&self, step: Step) -> io::Result<()> {
            self.steps.borrow_mut().push(step);
            if self.fails.borrow().contains(&step) {
                return Err(io::Error::other(format!("{step:?} failed")));
            }
            Ok(())
        }

        fn open(&self, held: Option<u8>) -> CartridgeFile {
            *self.file.borrow_mut() = held.map(|byte| vec![byte; 512]);
            CartridgeFile::new(Box::new(self.clone()), vec![held.unwrap_or(0xFF); 512])
        }

        fn held(&self) -> Option<Vec<u8>> {
            self.file.borrow().clone()
        }

        /// Another window does this.
        fn change(&self, at: usize, byte: u8) {
            self.file.borrow_mut().as_mut().unwrap()[at] = byte;
        }
    }

    impl Disk for Fake {
        fn read_at(&self, offset: usize, buf: &mut [u8]) -> io::Result<()> {
            self.step(Step::Read)?;
            let file = self.held().ok_or(io::ErrorKind::NotFound)?;
            buf.copy_from_slice(&file[offset..offset + buf.len()]);
            Ok(())
        }

        fn write_at(&self, offset: usize, data: &[u8]) -> Result<Vec<u8>, Refused> {
            let mut file = self.file.borrow_mut();
            let file = file
                .as_mut()
                .ok_or(io::Error::from(io::ErrorKind::NotFound))?;
            let part = &mut file[offset..][..data.len()];
            let mut step = self.step(Step::Write);
            if let Some(left) = self.writes_left.get() {
                self.writes_left.set(Some(left.saturating_sub(1)));
                if left == 0 {
                    step = Err(io::Error::other("no more writes"));
                }
            }
            if let Err(error) = step {
                let Some(readable) = self.torn.get() else {
                    return Err(error.into());
                };
                let before = part.to_vec();
                part[0] = data[0];
                let left = Some(if readable { part.to_vec() } else { before });
                return Err(Refused { error, left });
            }
            let before = part.to_vec();
            part.copy_from_slice(data);
            Ok(before)
        }

        fn sync(&self) -> io::Result<()> {
            self.step(Step::Sync)
        }

        fn create(&self, bytes: &[u8]) -> io::Result<()> {
            self.step(Step::Create)?;
            assert!(self.held().is_none(), "never over a file");
            *self.file.borrow_mut() = Some(bytes.to_vec());
            Ok(())
        }
    }

    const NEW: [u8; 4] = [1, 2, 3, 4];

    fn with_new(rest: u8) -> Vec<u8> {
        let mut bytes = vec![rest; 512];
        bytes[8..12].copy_from_slice(&NEW);
        bytes
    }

    #[test]
    fn what_the_disk_refuses_stays_in_memory_until_it_is_stored() {
        use Step::*;
        for (what, held, fails, refused_at_once) in [
            ("create", None, vec![Create], true),
            ("create and sync", None, vec![Sync], true),
            ("write", Some(7), vec![Write], true),
            ("write and read", Some(7), vec![Read, Write], true),
            ("flush", Some(7), vec![Sync], false),
        ] {
            let disk = Fake::default();
            let mut save = disk.open(held);
            let behind = save.behind();
            *disk.fails.borrow_mut() = fails.clone();
            save.write_from(8, &NEW);
            assert_eq!(behind.get(), refused_at_once, "{what}");
            for _ in 0..2 {
                assert!(save.flush().is_err(), "{what}");
                assert!(behind.get(), "{what}");
                assert!(
                    save.snapshot_bytes() == with_new(held.unwrap_or(0xFF)),
                    "{what}"
                );
            }
            if !fails.contains(&Sync) {
                assert_eq!(disk.held(), held.map(|byte| vec![byte; 512]), "{what}");
            }
            disk.fails.borrow_mut().clear();
            save.flush().unwrap();
            assert!(!behind.get(), "{what}");
            assert_eq!(disk.held(), Some(with_new(held.unwrap_or(0xFF))), "{what}");
        }
    }

    /// A disk that failed to sync may say that the next sync worked.
    #[test]
    fn after_a_failed_sync_the_bytes_are_written_again() {
        let disk = Fake::default();
        let mut save = disk.open(Some(7));
        save.write_from(8, &NEW);
        disk.fails.borrow_mut().push(Step::Sync);
        assert!(save.flush().is_err());
        save.write_from(100, &[7]);
        assert!(save.behind().get(), "written, but not synced");
        disk.fails.borrow_mut().clear();
        disk.steps.borrow_mut().clear();
        save.flush().unwrap();
        let steps = [Step::Read, Step::Write, Step::Write, Step::Sync];
        assert_eq!(*disk.steps.borrow(), steps);
        assert_eq!(disk.held(), Some(with_new(7)));
    }

    /// This session cannot tell it from another window that put them back.
    #[test]
    fn bytes_that_a_failed_sync_lost_wait_until_the_game_saves_again() {
        let disk = Fake::default();
        let mut save = disk.open(Some(7));
        save.write_from(8, &NEW);
        disk.fails.borrow_mut().push(Step::Sync);
        assert!(save.flush().is_err());
        *disk.file.borrow_mut() = Some(vec![7; 512]);
        disk.fails.borrow_mut().clear();
        assert!(save.flush().is_err() && save.behind().get());
        assert_eq!(disk.held(), Some(vec![7; 512]));
        assert!(save.snapshot_bytes() == with_new(7));
        save.write_from(8, &NEW);
        save.flush().unwrap();
        assert!(!save.behind().get());
        assert_eq!(disk.held(), Some(with_new(7)));
    }

    #[test]
    fn cartridge_recovery_keeps_five_pre_session_images() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("test.sav");
        for tag in 1..=8 {
            fs::write(&path, [tag; 512]).unwrap();
            let mut save = CartridgeFile::open(&path, SaveType::Eeprom4k).unwrap();
            save.write_from(0, &[99]);
            save.flush().unwrap();
        }
        let mut tags = Vec::new();
        for index in 0..=HISTORY {
            let file = path
                .with_file_name(history_folder(&path))
                .join(format!("session-{index}.bak"));
            if file.exists() {
                let bytes = fs::read(file).unwrap();
                assert_eq!(bytes, vec![bytes[0]; 512]);
                tags.push(bytes[0]);
            }
        }
        tags.sort();
        assert_eq!(tags, [4, 5, 6, 7, 8]);
    }

    #[test]
    fn cartridge_recovery_rescues_failed_and_volatile_saves_without_clobbering() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("saves/test.sav");
        let image = CartridgeFile::open(&path, SaveType::Eeprom4k).unwrap();
        let mut mounted = MountedCartridge::file(image);
        fs::write(&path, [6; 31]).unwrap();
        mounted.write_from(8, &NEW);
        let recovery = tmp.path().join("recovered");
        let rescued = |error: String| {
            let path = PathBuf::from(error.split_once("Recovery copy saved to ").unwrap().1);
            assert_eq!(
                path.parent().unwrap().canonicalize().unwrap(),
                recovery.canonicalize().unwrap()
            );
            path
        };
        let first = rescued(mounted.flush_or_rescue().unwrap_err());
        assert_eq!(fs::read(&path).unwrap(), [6; 31]);
        let (save, used) = crate::save_file::VolatileSave::new(SaveType::Eeprom4k);
        let mut volatile = MountedCartridge::volatile(save, used, path);
        volatile.flush_or_rescue().unwrap();
        volatile.write_from(0, &[8; 512]);
        let second = rescued(volatile.flush_or_rescue().unwrap_err());
        assert_ne!(first, second);
        assert_eq!(fs::read(second).unwrap(), [8; 512]);
        assert_eq!(fs::read(first).unwrap(), with_new(0xff));
    }

    #[test]
    fn mounted_digest_and_guest_reads_ignore_external_edits() {
        let disk = Fake::default();
        let mut save = disk.open(Some(7));
        save.write_from(8, &NEW);
        disk.change(100, 9);
        disk.steps.borrow_mut().clear();
        let seen = save.snapshot_bytes();
        assert_eq!((&seen[8..12], seen[100]), (&NEW[..], 7));
        let mut buf = [0];
        save.read_into(100, &mut buf);
        assert_eq!(buf, [7]);
        assert!(disk.steps.borrow().is_empty());
        disk.fails.borrow_mut().push(Step::Read);
        assert!(save.snapshot_bytes() == seen);
    }

    #[test]
    fn a_retry_keeps_what_another_window_wrote() {
        let disk = Fake::default();
        let mut save = disk.open(Some(7));
        disk.fails.borrow_mut().push(Step::Write);
        save.write_from(8, &NEW);
        disk.change(100, 9);
        disk.fails.borrow_mut().clear();
        save.flush().unwrap();
        let mut both = with_new(7);
        both[100] = 9;
        assert_eq!(disk.held(), Some(both));
        assert_eq!(save.snapshot_bytes()[100], 7);
    }

    /// The file keeps the other window's save, this game its own, and the
    /// player hears of it, until the game itself writes there again.
    #[test]
    fn a_retry_does_not_decide_between_two_windows() {
        for fails in [Step::Write, Step::Sync] {
            let disk = Fake::default();
            let mut save = disk.open(Some(7));
            disk.fails.borrow_mut().push(fails);
            save.write_from(8, &NEW);
            save.write_from(200, &NEW);
            assert!(save.flush().is_err());
            disk.change(9, 99);
            let theirs = disk.held();
            disk.fails.borrow_mut().clear();
            for _ in 0..2 {
                assert!(save.flush().is_err(), "{fails:?}");
                assert!(save.behind().get(), "{fails:?}");
                assert_eq!(disk.held(), theirs, "{fails:?}: all of it or nothing");
                let ours = save.snapshot_bytes();
                assert_eq!((&ours[8..12], &ours[200..204]), (&NEW[..], &NEW[..]));
            }
            save.write_from(8, &[5; 4]);
            save.flush().unwrap();
            assert!(!save.behind().get());
            let held = disk.held().unwrap();
            assert_eq!((&held[8..12], &held[200..204]), (&[5; 4][..], &NEW[..]));
        }
    }

    /// The disk took a part of a write, and then not even the old bytes.
    #[test]
    fn half_a_write_is_stored_over_only_if_it_could_be_read() {
        for (readable, comes_back) in [(true, false), (false, false), (false, true)] {
            let disk = Fake::default();
            let mut save = disk.open(Some(7));
            // Another window did this before the write, so it is no conflict.
            disk.change(9, 6);
            disk.torn.set(Some(readable));
            disk.fails.borrow_mut().push(Step::Write);
            save.write_from(8, &NEW);
            assert_eq!(disk.held().unwrap()[8..12], [1, 6, 7, 7]);
            disk.fails.borrow_mut().clear();
            if comes_back {
                disk.change(8, 7);
            }
            let known = readable || comes_back;
            assert_eq!(save.flush().is_ok(), known);
            assert_eq!(save.behind().get(), !known);
            if !known {
                assert_eq!(disk.held().unwrap()[8..12], [1, 6, 7, 7]);
                save.write_from(8, &NEW);
                save.flush().unwrap();
            }
            assert_eq!(disk.held(), Some(with_new(7)));
        }
    }

    #[test]
    fn mounted_digest_does_not_clear_publication_conflicts() {
        let disk = Fake::default();
        let mut save = disk.open(Some(7));
        disk.change(9, 6);
        assert_eq!(save.snapshot_bytes()[9], 7);
        disk.fails.borrow_mut().push(Step::Write);
        save.write_from(8, &NEW);
        disk.fails.borrow_mut().clear();
        assert!(save.flush().is_err());
        assert_eq!(disk.held().unwrap()[9], 6);
        save.write_from(8, &NEW);
        save.flush().unwrap();
        assert_eq!(disk.held(), Some(with_new(7)));
    }

    /// The second write of a retry fails, and so does taking the first back.
    #[test]
    fn a_retry_that_cannot_be_undone_knows_what_it_left() {
        for (torn, theirs) in [(None, false), (Some(true), false), (None, true)] {
            let disk = Fake::default();
            let mut save = disk.open(Some(7));
            disk.fails.borrow_mut().push(Step::Write);
            save.write_from(8, &NEW);
            save.write_from(80, &NEW);
            disk.fails.borrow_mut().clear();
            disk.writes_left.set(Some(1));
            disk.torn.set(torn);
            assert!(save.flush().is_err() && save.behind().get());
            disk.writes_left.set(None);
            if theirs {
                disk.change(8, 7);
            }
            let left = disk.held();
            assert_eq!(save.flush().is_err(), theirs, "{torn:?}");
            let mut both = with_new(7);
            both[80..84].copy_from_slice(&NEW);
            assert_eq!(disk.held(), if theirs { left } else { Some(both) });
        }
    }

    #[test]
    fn a_guessed_save_device_creates_its_file_only_when_the_guest_writes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("saves").join("game.sav");
        let open = |ty| CartridgeFile::open(&path, ty);

        let mut sram = open(SaveType::SramBanked).unwrap();
        let mut bytes = [0; 4];
        sram.read_into(0, &mut bytes);
        assert_eq!(bytes, [0xFF; 4]);
        sram.flush().unwrap();
        assert!(!path.exists());

        let mut eeprom = open(SaveType::Eeprom4k).unwrap();
        eeprom.write_from(8, &NEW);
        assert_eq!(fs::read(&path).unwrap(), with_new(0xFF), "before any flush");
        eeprom.flush().unwrap();
        let mut reopened = open(SaveType::Eeprom4k).unwrap();
        reopened.read_into(8, &mut bytes);
        assert_eq!(bytes, NEW);

        let before = fs::read(&path).unwrap();
        assert!(open(SaveType::SramBanked).is_err());
        assert_eq!(
            fs::read(&path).unwrap(),
            before,
            "a refused open must not resize"
        );
    }

    #[test]
    fn a_file_of_another_size_is_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("game.sav");
        let mut save = CartridgeFile::open(&path, SaveType::Eeprom4k).unwrap();
        fs::write(&path, "in the way").unwrap();
        save.write_from(8, &NEW);
        assert!(save.flush().is_err());
        assert_eq!(fs::read(&path).unwrap(), b"in the way");
        fs::remove_file(&path).unwrap();
        save.flush().unwrap();
        assert_eq!(fs::read(&path).unwrap(), with_new(0xFF));
    }

    /// A file on which another window acts just before this one creates it.
    struct SecondWindow {
        file: SaveFile,
        wrote: (usize, [u8; 8]),
    }

    impl Disk for SecondWindow {
        fn read_at(&self, offset: usize, buf: &mut [u8]) -> io::Result<()> {
            self.file.read_at(offset, buf)
        }

        fn write_at(&self, offset: usize, data: &[u8]) -> Result<Vec<u8>, Refused> {
            self.file.write_at(offset, data)
        }

        fn sync(&self) -> io::Result<()> {
            self.file.sync()
        }

        fn create(&self, bytes: &[u8]) -> io::Result<()> {
            let mut other = CartridgeFile::open(&self.file.path, SaveType::Eeprom4k)?;
            other.write_from(self.wrote.0, &self.wrote.1);
            other.flush()?;
            self.file.create(bytes)
        }
    }

    fn beaten_to_it(folder: &Path, wrote: (usize, [u8; 8])) -> (PathBuf, CartridgeFile) {
        let path = destination(&folder.join("game.sav")).unwrap();
        let file = SaveFile {
            path: path.clone(),
            len: 512,
            #[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
            confined: None,
        };
        let disk = Box::new(SecondWindow { file, wrote });
        (path, CartridgeFile::new(disk, vec![0xFF; 512]))
    }

    #[test]
    fn two_windows_that_both_create_the_save_keep_both_writes() {
        let tmp = tempfile::tempdir().unwrap();
        let (path, mut save) = beaten_to_it(tmp.path(), (80, [9; 8]));
        save.write_from(8, &NEW);
        save.flush().unwrap();
        let held = fs::read(&path).unwrap();
        assert_eq!((&held[8..12], &held[80..88]), (&NEW[..], &[9; 8][..]));
        assert_eq!(held.len(), 512);
    }

    #[cfg(unix)]
    mod on_unix {
        use super::*;
        use std::os::unix::fs::{symlink, MetadataExt as _, PermissionsExt as _};

        const EEPROM: SaveType = SaveType::Eeprom4k;

        fn allow(path: &Path, mode: u32) {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        }

        /// The first write was refused, so creating the file is a retry.
        #[test]
        fn a_retry_that_finds_a_new_save_there_does_not_write_over_it() {
            for (wrote, kept_both) in [(80, true), (8, false)] {
                let tmp = tempfile::tempdir().unwrap();
                let (path, mut save) = beaten_to_it(tmp.path(), (wrote, [9; 8]));
                allow(tmp.path(), 0o500);
                save.write_from(8, &[1; 8]);
                allow(tmp.path(), 0o700);
                assert!(save.behind().get() && !path.exists());
                assert_eq!(save.flush().is_ok(), kept_both);
                assert_eq!(save.behind().get(), !kept_both);
                let held = fs::read(&path).unwrap();
                assert_eq!(held[wrote], 9);
                assert_eq!(held[8] == 1, kept_both);
            }
        }

        #[test]
        fn a_save_is_written_in_place_behind_its_link_in_a_locked_folder() {
            let tmp = tempfile::tempdir().unwrap();
            let folder = tmp.path().join("elsewhere");
            fs::create_dir(&folder).unwrap();
            let (real, link) = (folder.join("real.sav"), tmp.path().join("game.sav"));
            fs::write(&real, [7; 512]).unwrap();
            allow(&real, 0o640);
            symlink(&real, &link).unwrap();
            let id = |path: &Path| {
                let file = fs::metadata(path).unwrap();
                (file.ino(), file.mode())
            };
            let before = id(&real);
            allow(&folder, 0o500);
            let mut save = CartridgeFile::open(&link, EEPROM).unwrap();
            save.write_from(8, &NEW);
            let stored = save.flush();
            allow(&folder, 0o700);
            stored.unwrap();
            assert!(link.is_symlink());
            assert_eq!(fs::read(&real).unwrap(), with_new(7));
            assert_eq!(id(&real), before);
        }

        #[test]
        fn a_link_to_a_save_that_is_not_there_yet_stays_a_link() {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("game.sav");
            let real = tmp.path().join("target.sav");
            symlink("target.sav", &path).unwrap();
            let mut save = CartridgeFile::open(&path, EEPROM).unwrap();
            save.write_from(8, &NEW);
            save.flush().unwrap();
            assert!(path.is_symlink(), "target made: {}", real.exists());
            assert_eq!(fs::read(&real).unwrap(), with_new(0xFF));
        }

        /// So the game keeps its saves in memory and the player is told at once:
        /// see [`crate::save_file::VolatileSave`].
        #[test]
        fn a_link_that_leads_nowhere_is_refused_and_nothing_is_made() {
            let tmp = tempfile::tempdir().unwrap();
            let (gone, link) = (tmp.path().join("gone"), tmp.path().join("link"));
            for (target, path) in [
                (gone.clone(), link.join("game.sav")),
                (gone.join("game.sav"), link.clone()),
                (link.clone(), link.clone()),
            ] {
                symlink(&target, &link).unwrap();
                assert!(CartridgeFile::open(&path, EEPROM).is_err(), "{target:?}");
                assert_eq!(fs::read_link(&link).unwrap(), target);
                assert!(!gone.exists());
                fs::remove_file(&link).unwrap();
            }
        }

        #[test]
        fn a_save_put_there_that_cannot_be_opened_is_left_alone() {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("game.sav");
            let mut save = CartridgeFile::open(&path, EEPROM).unwrap();
            fs::write(&path, [9; 2048]).unwrap();
            allow(&path, 0o400);
            save.write_from(8, &NEW);
            let stored = save.flush();
            assert_eq!(fs::read(&path).unwrap(), [9; 2048], "{stored:?}");
            assert!(stored.is_err() && save.behind().get());
            assert!(save.snapshot_bytes() == with_new(0xFF));
        }

        #[test]
        fn a_save_that_turned_read_only_keeps_what_another_window_wrote() {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("game.sav");
            fs::write(&path, [0; 512]).unwrap();
            let mut save = CartridgeFile::open(&path, EEPROM).unwrap();
            let mut other = CartridgeFile::open(&path, EEPROM).unwrap();
            other.write_from(80, &[9; 8]);
            other.flush().unwrap();
            allow(&path, 0o400);
            save.write_from(8, &NEW);
            let stored = save.flush();
            assert_eq!(fs::read(&path).unwrap()[80..88], [9; 8], "{stored:?}");
            assert!(stored.is_err());
            allow(&path, 0o600);
            save.flush().unwrap();
            let held = fs::read(&path).unwrap();
            assert_eq!((&held[8..12], &held[80..88]), (&NEW[..], &[9; 8][..]));
        }

        #[test]
        fn a_retry_leaves_out_what_was_written_before() {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("game.sav");
            fs::write(&path, [0; 512]).unwrap();
            let mut save = CartridgeFile::open(&path, EEPROM).unwrap();
            let mut other = CartridgeFile::open(&path, EEPROM).unwrap();
            save.write_from(8, &[1; 8]);
            assert_eq!(fs::read(&path).unwrap()[8], 1);
            other.write_from(8, &[2; 8]);
            other.flush().unwrap();
            allow(tmp.path(), 0o500);
            allow(&path, 0o400);
            save.write_from(80, &[3; 8]);
            allow(&path, 0o600);
            allow(tmp.path(), 0o700);
            assert!(save.behind().get());
            save.flush().unwrap();
            let held = fs::read(&path).unwrap();
            assert_eq!((held[80], held[8]), (3, 2));
        }

        #[test]
        fn a_saves_folder_that_leads_to_another_profile_gets_nothing() {
            let tmp = tempfile::tempdir().unwrap();
            let [one, two, saves] = ["one", "two", "saves"].map(|name| tmp.path().join(name));
            for (folder, mark) in [(&one, 1), (&two, 2)] {
                fs::create_dir(folder).unwrap();
                fs::write(folder.join("game.sav"), [mark; 512]).unwrap();
            }
            symlink(&one, &saves).unwrap();
            let mut save = CartridgeFile::open(&saves.join("game.sav"), EEPROM).unwrap();
            fs::remove_file(&saves).unwrap();
            symlink(&two, &saves).unwrap();
            save.write_from(8, &NEW);
            save.flush().unwrap();
            assert_eq!(fs::read(two.join("game.sav")).unwrap(), [2; 512]);
            assert_eq!(fs::read(one.join("game.sav")).unwrap(), with_new(1));
        }

        /// The other window's save can be any mixture of the old bytes and those
        /// that this one has not stored.
        fn another_window_saves_after(sync_failed: bool) {
            for theirs in [[0, 1, 0, 1, 1, 0, 0, 1], [9; 8]] {
                let tmp = tempfile::tempdir().unwrap();
                let path = tmp.path().join("game.sav");
                fs::write(&path, [0; 512]).unwrap();
                let mut save = CartridgeFile::open(&path, EEPROM).unwrap();
                let mut other = CartridgeFile::open(&path, EEPROM).unwrap();
                if !sync_failed {
                    allow(&path, 0o400);
                }
                save.write_from(8, &[1; 8]);
                allow(&path, 0o400);
                assert!(save.flush().is_err());
                assert!(save.behind().get());
                allow(&path, 0o600);
                other.write_from(8, &theirs);
                other.flush().unwrap();
                let stored = save.flush();
                assert_eq!(fs::read(&path).unwrap()[8..16], theirs, "{stored:?}");
                assert!(stored.is_err() && save.behind().get());
            }
        }

        #[test]
        fn another_windows_save_after_a_failed_sync_is_kept() {
            another_window_saves_after(true);
        }

        #[test]
        fn another_windows_save_after_a_refused_write_is_kept() {
            another_window_saves_after(false);
        }

        #[test]
        fn what_the_game_saves_over_a_conflict_is_stored_by_the_next_flush() {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("game.sav");
            fs::write(&path, [0; 512]).unwrap();
            let mut save = CartridgeFile::open(&path, EEPROM).unwrap();
            let mut other = CartridgeFile::open(&path, EEPROM).unwrap();
            allow(&path, 0o400);
            save.write_from(8, &[1; 8]);
            allow(&path, 0o600);
            other.write_from(8, &[2; 8]);
            other.flush().unwrap();
            assert!(save.flush().is_err());
            save.write_from(8, &[3; 8]);
            assert!(save.behind().get(), "the player goes on being warned");
            save.flush().unwrap();
            assert_eq!(fs::read(&path).unwrap()[8..16], [3; 8]);
        }

        fn limit_files(to: Option<libc::rlim_t>) {
            unsafe {
                libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
                let mut limit = std::mem::zeroed();
                assert_eq!(libc::getrlimit(libc::RLIMIT_FSIZE, &mut limit), 0);
                limit.rlim_cur = to.unwrap_or(limit.rlim_max);
                assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
            }
        }

        /// In its own process, because the limit is one of the process.
        #[test]
        fn a_retry_that_fails_half_way_leaves_the_old_save() {
            const CHILD: &str = "HALF_A_RETRY_CHILD";
            if std::env::var_os(CHILD).is_none() {
                let name = "a_retry_that_fails_half_way_leaves_the_old_save";
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--nocapture", name])
                    .env(CHILD, "1")
                    .output()
                    .unwrap();
                let said = String::from_utf8_lossy(&output.stdout);
                let ran = output.status.success() && said.contains("1 passed");
                assert!(ran, "{output:?}");
                return;
            }
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("game.sav");
            fs::write(&path, [7; 512]).unwrap();
            let mut save = CartridgeFile::open(&path, EEPROM).unwrap();
            allow(&path, 0o400);
            save.write_from(8, &[1; 8]);
            save.write_from(80, &[2; 8]);
            allow(&path, 0o600);
            // The second time the disk takes half of the second range.
            for room in [64, 84] {
                limit_files(Some(room));
                for _ in 0..3 {
                    assert!(save.flush().is_err());
                }
                limit_files(None);
                assert!(save.behind().get());
                assert_eq!(fs::read(&path).unwrap(), [7; 512], "{room}");
            }
            save.flush().unwrap();
            let held = fs::read(&path).unwrap();
            assert_eq!((held[8], held[80], held[87]), (1, 2, 2));
        }

        /// The place that the game started with is itself a link now, or gone.
        #[test]
        fn a_save_whose_place_leads_elsewhere_waits_for_it() {
            for file_is_linked in [true, false] {
                for theirs in [Some([2; 512]), None] {
                    let tmp = tempfile::tempdir().unwrap();
                    let [one, two, away] = ["one", "two", "away"].map(|name| tmp.path().join(name));
                    fs::create_dir(&one).unwrap();
                    fs::create_dir(&two).unwrap();
                    let (path, other) = (one.join("game.sav"), two.join("game.sav"));
                    fs::write(&path, [1; 512]).unwrap();
                    if let Some(theirs) = theirs {
                        fs::write(&other, theirs).unwrap();
                    }
                    let mut save = CartridgeFile::open(&path, EEPROM).unwrap();
                    let (moved, target) = if file_is_linked {
                        (&path, &other)
                    } else {
                        (&one, &two)
                    };
                    fs::rename(moved, &away).unwrap();
                    symlink(target, moved).unwrap();
                    save.write_from(8, &NEW);
                    assert!(save.flush().is_err());
                    assert!(save.behind().get());
                    let held = fs::read(&other).ok();
                    assert_eq!(held, theirs.map(Vec::from), "{file_is_linked}");
                    fs::remove_file(moved).unwrap();
                    if !file_is_linked {
                        assert!(save.flush().is_err());
                        assert!(!one.exists(), "a folder that is gone stays gone");
                    }
                    fs::rename(&away, moved).unwrap();
                    save.flush().unwrap();
                    assert!(!save.behind().get());
                    assert_eq!(fs::read(&path).unwrap(), with_new(1));
                }
            }
        }
    }
}
