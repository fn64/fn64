//! The cartridge save of a running game, stored in the player's `.sav` file.
//!
//! That file is never replaced: fn64 creates it if there is none, and after
//! that writes only what the game changed, in place. What the disk refuses
//! stays in memory, where the game goes on reading it, until a later write or
//! flush stores it. So a full disk or a locked folder costs the player nothing
//! while the game runs, and the flush before the game ends says whether
//! anything would be lost: see [`crate::save_file::CartridgeWatch`].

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
    fn write_at(&self, offset: usize, data: &[u8]) -> io::Result<Vec<u8>>;
    fn sync(&self) -> io::Result<()>;
    /// Make the file, which is [`io::ErrorKind::AlreadyExists`] if there is
    /// anything at its path.
    fn create(&self, bytes: &[u8]) -> io::Result<()>;
}

/// Opens the file each time: another window with the same game may have made
/// it, or something may have moved it, and a write to the old one would be lost
/// without an error.
struct SaveFile {
    /// Without any link in it: see [`destination`].
    path: PathBuf,
    len: usize,
}

/// Where a save at `path` really is, or would be made. Only its own folder is
/// created. A link to a folder that is not there is an error: the disk that
/// holds the player's save may not be connected.
fn destination(path: &Path) -> io::Result<PathBuf> {
    fs::create_dir_all(folder(path))?;
    follow(path)
}

fn follow(path: &Path) -> io::Result<PathBuf> {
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
        let file = OpenOptions::new().read(true).write(true).open(&self.path)?;
        // After opening, so that it holds for the file that was opened.
        still_leads_here(&self.path)?;
        let held = file.metadata()?.len();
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

    fn write_at(&self, offset: usize, data: &[u8]) -> io::Result<Vec<u8>> {
        let (mut file, mut before) = (self.open()?, vec![0; data.len()]);
        read_part(&mut file, offset, &mut before)?;
        write_part(&mut file, offset, data).inspect_err(|_| {
            // The disk may have taken the first part.
            let _ = write_part(&mut file, offset, &before);
        })?;
        Ok(before)
    }

    fn sync(&self) -> io::Result<()> {
        self.open()?.sync_data()
    }

    fn create(&self, bytes: &[u8]) -> io::Result<()> {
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
    /// What the file held before the bytes that are not stored durably.
    before: Vec<u8>,
    /// Whether any byte is only in memory.
    behind: Rc<Cell<bool>>,
}

impl CartridgeFile {
    pub fn open(path: &Path, save_type: fn64_runtime::SaveType) -> io::Result<Self> {
        let len = save_type.byte_len();
        let disk = SaveFile {
            path: destination(path)?,
            len,
        };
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
            before: image.clone(),
            image,
            behind: Rc::default(),
        }
    }

    /// `true` while the game has stored something that the file does not hold.
    pub fn behind(&self) -> Rc<Cell<bool>> {
        self.behind.clone()
    }

    fn put(&mut self, offset: usize, data: &[u8]) -> io::Result<()> {
        let before = self.disk.write_at(offset, data)?;
        for (at, (&new, old)) in (offset..).zip(data.iter().zip(before)) {
            // After a failed sync the file can go back to what it held at the
            // last one that worked, however often it was written since.
            if self.stored[at] == Stored::Durably {
                self.before[at] = old;
            }
            self.image[at] = new;
            self.stored[at] = Stored::Unsynced;
        }
        Ok(())
    }

    fn create(&mut self, image: Vec<u8>) -> io::Result<()> {
        self.disk.create(&image)?;
        self.before.clone_from(&image);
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

    /// Store what is only in memory. If another window has changed any of it in
    /// the file, nothing is written: the file keeps that window's save, and
    /// this game keeps its own until it ends.
    fn catch_up(&mut self) -> io::Result<()> {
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
        let refused = |at: &usize| self.stored[*at] == Stored::No;
        if (0..file.len())
            .filter(refused)
            .any(|at| file[at] != self.before[at] && file[at] != self.image[at])
        {
            return Err(io::Error::other(
                "another window has changed the same part of the save",
            ));
        }
        while let Some(range) = self.first_refused() {
            self.put(range.start, &self.image[range].to_vec())?;
        }
        self.sync()?;
        self.behind.set(false);
        Ok(())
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
            put => return put,
        }
        let mut image = self.image.clone();
        image[offset..offset + data.len()].copy_from_slice(data);
        match self.create(image) {
            // Another window was first, and may have stored more than this.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => self.put(offset, data),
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
                Stored::Durably if read.is_ok() => self.image[at] = *byte,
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
        let mut held = vec![0; data.len()];
        if self.disk.read_at(offset, &mut held).is_ok() {
            self.before[range.clone()].copy_from_slice(&held);
        } else {
            for at in range.clone() {
                if self.stored[at] != Stored::No {
                    self.before[at] = self.image[at];
                }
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

        fn write_at(&self, offset: usize, data: &[u8]) -> io::Result<Vec<u8>> {
            let mut file = self.file.borrow_mut();
            let part = &mut file.as_mut().ok_or(io::ErrorKind::NotFound)?[offset..][..data.len()];
            self.step(Step::Write)?;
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
        // The second time the disk has lost them.
        for lost in [false, true] {
            let disk = Fake::default();
            let mut save = disk.open(Some(7));
            save.write_from(8, &[6; 4]);
            save.write_from(8, &NEW);
            *disk.fails.borrow_mut() = vec![Step::Sync];
            assert!(save.flush().is_err());
            save.write_from(100, &[7]);
            assert!(save.behind().get(), "written, but not synced");
            if lost {
                *disk.file.borrow_mut() = Some(vec![7; 512]);
            }
            disk.fails.borrow_mut().clear();
            disk.steps.borrow_mut().clear();
            save.flush().unwrap();
            let steps = [Step::Read, Step::Write, Step::Write, Step::Sync];
            assert_eq!(*disk.steps.borrow(), steps, "{lost}");
            assert_eq!(disk.held(), Some(with_new(7)), "{lost}");
        }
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

    /// The disk took a part of a write, and then neither the rest nor the old
    /// bytes. That part is this window's own.
    #[test]
    fn half_a_write_is_not_another_window() {
        let disk = Fake::default();
        let mut save = disk.open(Some(7));
        disk.fails.borrow_mut().push(Step::Write);
        save.write_from(8, &NEW);
        disk.change(8, NEW[0]);
        save.write_from(8, &[5; 4]);
        disk.fails.borrow_mut().clear();
        save.flush().unwrap();
        assert_eq!(disk.held().unwrap()[7..13], [7, 5, 5, 5, 5, 7]);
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

        fn write_at(&self, offset: usize, data: &[u8]) -> io::Result<Vec<u8>> {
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
