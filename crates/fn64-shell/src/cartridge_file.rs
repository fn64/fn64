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

use std::cell::Cell;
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
struct SaveFile {
    /// Without any link in it: see [`destination`] / [`confined_destination`].
    path: PathBuf,
    len: usize,
    /// When `Some`, every open/create enforces non-symlink confinement inside
    /// this canonical child profile root.
    confined_root: Option<PathBuf>,
}

/// Resolve `path` strictly within `confined_root` without creating any missing
/// directory or following any symlink along the relative subpath or final file.
///
/// Used by isolated M2 mod profiles so child saves under `mods/v1/<B>/<R>` can
/// never escape via symlinks into outer saves or recreate deleted child folders.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
pub fn confined_destination(confined_root: &Path, path: &Path) -> io::Result<PathBuf> {
    let root_sym = fs::symlink_metadata(confined_root)?;
    if root_sym.file_type().is_symlink() || !root_sym.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "confined save root is a symlink or not a directory",
        ));
    }
    let canonical_root = fs::canonicalize(confined_root)?;
    let rel = path.strip_prefix(confined_root).map_err(|_| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "save path is outside its confined child profile root",
        )
    })?;
    let mut comps = Vec::new();
    for comp in rel.components() {
        match comp {
            std::path::Component::Normal(s) => comps.push(s.to_os_string()),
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

    let mut cur = canonical_root.clone();
    let last_idx = comps.len() - 1;
    for (idx, comp) in comps.iter().enumerate() {
        cur.push(comp);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "confined save path traverses a symlink",
                    ));
                }
                if idx < last_idx {
                    if !meta.file_type().is_dir() {
                        return Err(io::Error::new(
                            io::ErrorKind::NotADirectory,
                            "confined save parent component is not a directory",
                        ));
                    }
                } else if !meta.file_type().is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "confined save file is not a regular file",
                    ));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound && idx == last_idx => {
                // First-write save file need not exist yet, but every parent
                // directory must already exist.
            }
            Err(err) => return Err(err),
        }
    }

    if !cur.starts_with(&canonical_root) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "resolved confined save path escapes child profile root",
        ));
    }
    Ok(cur)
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
        let mut opts = OpenOptions::new();
        opts.read(true).write(true);
        #[cfg(unix)]
        if self.confined_root.is_some() {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        let file = opts.open(&self.path)?;
        // After opening, so that it holds for the file that was opened.
        still_leads_here(&self.path)?;
        if let Some(root) = &self.confined_root {
            if !self.path.starts_with(root) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "save file escaped confined child profile root",
                ));
            }
        }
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
        still_leads_here(folder(&self.path))?;
        if let Some(root) = &self.confined_root {
            if !folder(&self.path).starts_with(root) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "save folder escaped confined child profile root",
                ));
            }
        }
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if self.confined_root.is_some() {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = opts.open(&self.path)?;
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
            confined_root: None,
        };
        Self::open_with_disk(disk, save_type)
    }

    /// Open a cartridge save strictly confined inside `confined_root` (no
    /// symlink traversal, no directory creation, `O_NOFOLLOW` on Unix).
    #[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
    pub fn open_confined(
        confined_root: &Path,
        path: &Path,
        save_type: fn64_runtime::SaveType,
    ) -> io::Result<Self> {
        let len = save_type.byte_len();
        let canonical_root = fs::canonicalize(confined_root)?;
        let disk = SaveFile {
            path: confined_destination(confined_root, path)?,
            len,
            confined_root: Some(canonical_root),
        };
        Self::open_with_disk(disk, save_type)
    }

    fn open_with_disk(disk: SaveFile, save_type: fn64_runtime::SaveType) -> io::Result<Self> {
        let len = disk.len;
        let mut image = vec![0xFF; len];
        match disk.read_at(0, &mut image) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "{error} as {save_type:?} has; set `save-type` for this ROM in fn64.toml"
                    ),
                ))
            }
            Err(error) => return Err(error),
        }
        Ok(Self::new(Box::new(disk), image))
    }

    fn new(disk: Box<dyn Disk>, image: Vec<u8>) -> Self {
        Self {
            disk,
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
        let read = self.disk.read_at(offset, buf);
        if let Err(error) = &read {
            if error.kind() != io::ErrorKind::NotFound && !self.behind.get() {
                eprintln!("[fn64-shell] ERROR: reading the cartridge save failed: {error}");
            }
        }
        for (at, byte) in (offset..).zip(buf) {
            match self.stored[at] {
                Stored::Durably if read.is_ok() => {
                    self.image[at] = *byte;
                    self.expected[at] = *byte;
                }
                Stored::Unsynced if read.is_ok() => {}
                _ => *byte = self.image[at],
            }
        }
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
    use fn64_runtime::{SaveStorage as _, SaveType};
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
    fn a_failed_read_gives_the_game_what_it_stored() {
        let disk = Fake::default();
        let mut save = disk.open(Some(7));
        save.write_from(8, &NEW);
        disk.change(100, 9);
        let seen = save.snapshot_bytes();
        assert_eq!((&seen[8..12], seen[100]), (&NEW[..], 9));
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
        assert!(save.snapshot_bytes()[100] == 9);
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
    fn what_the_game_has_read_is_no_conflict() {
        let disk = Fake::default();
        let mut save = disk.open(Some(7));
        disk.change(9, 6);
        assert_eq!(save.snapshot_bytes()[9], 6);
        disk.fails.borrow_mut().push(Step::Write);
        save.write_from(8, &NEW);
        disk.fails.borrow_mut().clear();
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
            confined_root: None,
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
