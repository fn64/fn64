//! The cartridge save of a running game, stored in the player's `.sav` file.
//!
//! What the disk refuses stays in memory, where the game goes on reading it,
//! until a later write or flush stores it. So a full disk or a locked folder
//! costs the player nothing while the game runs, and the flush before the game
//! ends says whether anything would be lost: see
//! [`crate::save_file::CartridgeWatch`].

use std::cell::Cell;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::save_file::write_atomic;

/// The save file as [`CartridgeFile`] uses it. A file that is not there is
/// [`io::ErrorKind::NotFound`], one of another size `InvalidData`.
trait Disk {
    fn read(&self) -> io::Result<Vec<u8>>;
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> io::Result<()>;
    /// Change a part of the file, which is there already.
    fn write_at(&self, offset: usize, data: &[u8]) -> io::Result<()>;
    fn sync(&self) -> io::Result<()>;
    /// Create the file, or exchange it for another. It holds `bytes` durably
    /// after that, or if that fails what it held before.
    fn replace(&self, bytes: &[u8]) -> io::Result<()>;
}

/// Opens the file each time: another window with the same game may have
/// exchanged it, and a write to the old one would be lost without an error.
struct SaveFile {
    path: PathBuf,
    len: usize,
}

impl SaveFile {
    fn open(&self) -> io::Result<File> {
        let file = OpenOptions::new().read(true).write(true).open(&self.path)?;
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
    fn read(&self) -> io::Result<Vec<u8>> {
        let mut bytes = vec![0; self.len];
        self.read_at(0, &mut bytes)?;
        Ok(bytes)
    }

    fn read_at(&self, offset: usize, buf: &mut [u8]) -> io::Result<()> {
        read_part(&mut self.open()?, offset, buf)
    }

    fn write_at(&self, offset: usize, data: &[u8]) -> io::Result<()> {
        let (mut file, mut before) = (self.open()?, vec![0; data.len()]);
        read_part(&mut file, offset, &mut before)?;
        write_part(&mut file, offset, data).inspect_err(|_| {
            // The disk may have taken the first part.
            let _ = write_part(&mut file, offset, &before);
        })
    }

    fn sync(&self) -> io::Result<()> {
        self.open()?.sync_data()
    }

    fn replace(&self, bytes: &[u8]) -> io::Result<()> {
        // A link to the save stays one.
        let path = fs::canonicalize(&self.path).unwrap_or_else(|_| self.path.clone());
        match write_atomic(&path, bytes) {
            // The folder may take no new file while the save can be written.
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => self
                .write_at(0, bytes)
                .and_then(|()| self.sync())
                .map_err(|_| error),
            stored => stored,
        }
    }
}

/// The save device's type may only be a guess, for a ROM supplied at runtime.
/// So the file appears on the first guest write: a wrong guess the game never
/// writes through leaves nothing behind to conflict with the right device
/// later. An existing file of another device's size is refused.
pub struct CartridgeFile {
    disk: Box<dyn Disk>,
    /// What the chip holds, as far as this session knows.
    image: Vec<u8>,
    /// The bytes written since the file last had everything durably.
    fresh: Vec<bool>,
    /// Whether the file lacks some of them.
    behind: Rc<Cell<bool>>,
}

impl CartridgeFile {
    pub fn open(path: &Path, save_type: fn64_runtime::SaveType) -> io::Result<Self> {
        let len = save_type.byte_len();
        let disk = SaveFile {
            path: path.to_path_buf(),
            len,
        };
        let image = match disk.read() {
            Ok(image) => image,
            Err(error) if error.kind() == io::ErrorKind::NotFound => vec![0xFF; len],
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "{error} as {save_type:?} has; set `save-type` for this ROM in fn64.toml"
                    ),
                ))
            }
            Err(error) => return Err(error),
        };
        Ok(Self::new(Box::new(disk), image))
    }

    fn new(disk: Box<dyn Disk>, image: Vec<u8>) -> Self {
        Self {
            disk,
            fresh: vec![false; image.len()],
            image,
            behind: Rc::default(),
        }
    }

    /// `true` while the game has stored something that the file does not hold.
    pub fn behind(&self) -> Rc<Cell<bool>> {
        self.behind.clone()
    }

    /// Put everything into the file at once.
    fn store(&mut self) -> io::Result<()> {
        // The rest of the file as it is: another window may have written there.
        let mut bytes = match self.disk.read() {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::InvalidData => return Err(error),
            Err(_) => self.image.clone(),
        };
        for (at, _) in self.fresh.iter().enumerate().filter(|(_, fresh)| **fresh) {
            bytes[at] = self.image[at];
        }
        self.disk.replace(&bytes)?;
        self.image = bytes;
        self.fresh.fill(false);
        self.behind.set(false);
        Ok(())
    }
}

impl fn64_runtime::SaveStorage for CartridgeFile {
    fn len(&self) -> usize {
        self.image.len()
    }

    fn read_into(&mut self, offset: usize, buf: &mut [u8]) {
        let held = &self.image[offset..offset + buf.len()];
        if self.behind.get() {
            return buf.copy_from_slice(held);
        }
        match self.disk.read_at(offset, buf) {
            Ok(()) => {}
            Err(error) => {
                if error.kind() != io::ErrorKind::NotFound {
                    eprintln!("[fn64-shell] ERROR: reading the cartridge save failed: {error}");
                }
                buf.copy_from_slice(held);
            }
        }
    }

    fn write_from(&mut self, offset: usize, data: &[u8]) {
        let range = offset..offset + data.len();
        self.image[range.clone()].copy_from_slice(data);
        self.fresh[range].fill(true);
        if !self.behind.get() {
            match self.disk.write_at(offset, data) {
                Ok(()) => return,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    eprintln!("[fn64-shell] ERROR: writing the cartridge save failed: {error}");
                }
            }
        }
        let known = self.behind.replace(true);
        if let Err(error) = self.store() {
            if !known {
                eprintln!("[fn64-shell] ERROR: the cartridge save is only in memory: {error}");
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.behind.get() {
            if !self.fresh.contains(&true) {
                return Ok(());
            }
            match self.disk.sync() {
                Ok(()) => {
                    self.fresh.fill(false);
                    return Ok(());
                }
                // A second sync can succeed although the bytes of the first
                // are gone, so only a new file counts from here on.
                Err(error) => {
                    eprintln!("[fn64-shell] ERROR: syncing the cartridge save failed: {error}");
                    self.behind.set(true);
                }
            }
        }
        self.store()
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
        Replace,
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
    }

    impl Disk for Fake {
        fn read(&self) -> io::Result<Vec<u8>> {
            self.step(Step::Read)?;
            self.held().ok_or_else(|| io::ErrorKind::NotFound.into())
        }

        fn read_at(&self, offset: usize, buf: &mut [u8]) -> io::Result<()> {
            buf.copy_from_slice(&self.read()?[offset..offset + buf.len()]);
            Ok(())
        }

        fn write_at(&self, offset: usize, data: &[u8]) -> io::Result<()> {
            match self.file.borrow_mut().as_mut() {
                None => return Err(io::ErrorKind::NotFound.into()),
                Some(file) => {
                    self.step(Step::Write)?;
                    file[offset..offset + data.len()].copy_from_slice(data);
                }
            }
            Ok(())
        }

        fn sync(&self) -> io::Result<()> {
            self.step(Step::Sync)
        }

        fn replace(&self, bytes: &[u8]) -> io::Result<()> {
            self.step(Step::Replace)?;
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
            ("create", None, vec![Replace], true),
            ("write", Some(7), vec![Write, Replace], true),
            ("write and read", Some(7), vec![Read, Write, Replace], true),
            ("flush", Some(7), vec![Sync, Replace], false),
        ] {
            let disk = Fake::default();
            let mut save = disk.open(held);
            let behind = save.behind();
            *disk.fails.borrow_mut() = fails;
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
            if refused_at_once {
                assert_eq!(disk.held(), held.map(|byte| vec![byte; 512]), "{what}");
            }
            disk.fails.borrow_mut().clear();
            save.flush().unwrap();
            assert!(!behind.get(), "{what}");
            assert_eq!(disk.held(), Some(with_new(held.unwrap_or(0xFF))), "{what}");
        }
    }

    #[test]
    fn a_new_file_takes_what_the_old_one_refused() {
        for fails in [Step::Write, Step::Sync] {
            let disk = Fake::default();
            let mut save = disk.open(Some(7));
            disk.fails.borrow_mut().push(fails);
            save.write_from(8, &NEW);
            save.flush().unwrap();
            assert!(!save.behind().get(), "{fails:?}");
            assert_eq!(disk.held(), Some(with_new(7)), "{fails:?}");
        }
    }

    /// A disk that failed to sync may say that the next sync worked.
    #[test]
    fn after_a_failed_sync_only_a_new_file_will_do() {
        let disk = Fake::default();
        let mut save = disk.open(Some(7));
        save.write_from(8, &NEW);
        *disk.fails.borrow_mut() = vec![Step::Sync, Step::Replace];
        assert!(save.flush().is_err());
        disk.fails.borrow_mut().clear();
        disk.steps.borrow_mut().clear();
        save.flush().unwrap();
        assert_eq!(*disk.steps.borrow(), [Step::Read, Step::Replace]);
    }

    #[test]
    fn a_failed_read_gives_the_game_what_it_stored() {
        let disk = Fake::default();
        let mut save = disk.open(Some(7));
        save.write_from(8, &NEW);
        disk.fails.borrow_mut().push(Step::Read);
        assert!(save.snapshot_bytes() == with_new(7));
    }

    #[test]
    fn storing_everything_keeps_what_another_window_wrote() {
        let disk = Fake::default();
        let mut save = disk.open(Some(7));
        *disk.fails.borrow_mut() = vec![Step::Write, Step::Replace];
        save.write_from(8, &NEW);
        disk.file.borrow_mut().as_mut().unwrap()[100] = 9;
        disk.fails.borrow_mut().clear();
        save.flush().unwrap();
        let mut both = with_new(7);
        both[100] = 9;
        assert_eq!(disk.held(), Some(both));
        assert!(save.snapshot_bytes()[100] == 9);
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

    #[cfg(unix)]
    #[test]
    fn a_save_is_exchanged_behind_its_link_and_written_in_a_locked_folder() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("elsewhere");
        fs::create_dir(&folder).unwrap();
        let (real, link) = (folder.join("real.sav"), tmp.path().join("game.sav"));
        fs::write(&real, [7; 512]).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let file = SaveFile {
            path: link.clone(),
            len: 512,
        };
        file.replace(&[8; 512]).unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(fs::read(&real).unwrap(), [8; 512]);

        let allow = |mode| fs::set_permissions(&folder, fs::Permissions::from_mode(mode)).unwrap();
        allow(0o500);
        let stored = file.replace(&[9; 512]);
        allow(0o700);
        stored.unwrap();
        assert_eq!(fs::read(&real).unwrap(), [9; 512]);
    }
}
