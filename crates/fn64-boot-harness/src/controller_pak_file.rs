//! A player's Controller Pak image on disk, bound to the file one session
//! opened.
//!
//! These are real saves, so every replacement first proves that the lock is
//! still the one in the folder and that the file still is, byte for byte, what
//! this session last saw there. Anything else (a moved folder, a file that
//! changed, appeared or disappeared, a link, a read-only file) is an error that
//! leaves the disk alone; the bytes stay unsaved in the mounted pak. Every step
//! goes through the folder the session opened, so a session whose folder was
//! moved aside cannot touch the one that took its place. What is left is the
//! instant between the last proof and the rename, against a program that
//! ignores the lock.

use std::cell::RefCell;
use std::ffi::{OsStr, OsString};
use std::fs::{self, Metadata};
use std::io;
use std::path::{Path, PathBuf};

use crate::pinned_dir::{Access, FileId, PinnedDir};

/// What this session last saw at the image's path.
struct Seen {
    bytes: Vec<u8>,
    id: FileId,
}

struct OnDisk {
    /// `None` until a new pak is first written.
    seen: Option<Seen>,
    /// The last rename may not survive a power loss yet.
    unsynced: bool,
}

/// A Controller Pak image and its exclusive host writer for one play session.
/// The lock lives beside the image because renaming replaces the image inode.
pub struct ControllerPakFile {
    path: PathBuf,
    name: OsString,
    folder: PinnedDir,
    lock_path: PathBuf,
    lock: fs::File,
    on_disk: RefCell<OnDisk>,
}

impl ControllerPakFile {
    /// Open the pak of one game. `saves_dir` must exist: an empty folder made
    /// here could stand in for a profile on a drive that is not connected.
    pub fn open(
        saves_dir: &Path,
        rom_sha256: &str,
    ) -> io::Result<(Self, fn64_runtime::ControllerPak)> {
        let path =
            crate::save_file::save_path_for_sha(saves_dir, rom_sha256).with_extension("p1.mpk");
        Self::open_at(saves_dir, &path).map_err(|error| named(&path, error))
    }

    fn open_at(saves_dir: &Path, path: &Path) -> io::Result<(Self, fn64_runtime::ControllerPak)> {
        let folder = PinnedDir::open(saves_dir).map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => io::Error::new(error.kind(), "the saves folder is missing"),
            _ => error,
        })?;
        let lock_path = path.with_extension("mpk.lock");
        let lock = folder.open_or_create(file_name(&lock_path))?;
        lock.try_lock().map_err(io::Error::from)?;
        let name = file_name(path).to_owned();
        let file = Self {
            path: path.to_owned(),
            name,
            folder,
            lock_path,
            lock,
            on_disk: RefCell::new(OnDisk {
                seen: None,
                unsynced: false,
            }),
        };
        file.require_lock_in_place()?;
        let Some((bytes, metadata)) = file.folder.read(&file.name, Access::Replace)? else {
            return Ok((file, fn64_runtime::ControllerPak::new()));
        };
        // An empty file is no exception. Nothing says that fn64 left it.
        let len = bytes.len();
        let pak =
            fn64_runtime::ControllerPak::from_raw_image(bytes.clone().into()).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid {len}-byte Controller Pak bank image"),
                )
            })?;
        file.on_disk.borrow_mut().seen = Some(Seen {
            bytes,
            id: FileId::of(&metadata),
        });
        // Interrupted replacements, whose image never became the pak. The lock
        // says no writer is alive, and the pak itself is good. One that cannot
        // be removed is in nobody's way.
        let _ = file.folder.remove_stages(|target| target == file.name);
        Ok((file, pak))
    }

    pub fn flush_port_one(&self) -> io::Result<()> {
        fn64_abi::flush_controller_pak(0, |image| self.write_image(image))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn name(&self) -> &OsStr {
        &self.name
    }

    /// The folder this session opened, wherever it is now. What belongs to the
    /// pak goes there and not to its path.
    pub fn folder(&self) -> &PinnedDir {
        &self.folder
    }

    /// The image on disk, or `None` before a new pak is first written. An error
    /// if it is not the file this session opened or last wrote.
    pub fn read_image(&self) -> io::Result<Option<Vec<u8>>> {
        let on_disk = self.on_disk.borrow();
        self.require_unchanged(&on_disk)
            .map_err(|error| named(&self.path, error))?;
        Ok(on_disk.seen.as_ref().map(|seen| seen.bytes.clone()))
    }

    pub fn write_image(&self, image: &[u8]) -> io::Result<()> {
        self.replace(image)
            .map_err(|error| named(&self.path, error))
    }

    fn replace(&self, image: &[u8]) -> io::Result<()> {
        let mut on_disk = self.on_disk.borrow_mut();
        let current = self.require_unchanged(&on_disk)?;
        reached(Step::Checked);
        if on_disk
            .seen
            .as_ref()
            .is_some_and(|seen| seen.bytes == image)
        {
            if on_disk.unsynced {
                self.folder.sync()?;
                on_disk.unsynced = false;
            }
            return Ok(());
        }

        let permissions = current.map(|metadata| metadata.permissions());
        let staged = self.folder.stage(&self.name, image, permissions)?;
        self.require_unchanged(&on_disk)?;
        reached(Step::AboutToPublish);
        if on_disk.seen.is_some() {
            staged.replace(&self.name)?;
        } else {
            staged
                .install(&self.name)
                .map_err(|error| match error.kind() {
                    io::ErrorKind::AlreadyExists => appeared(),
                    _ => error,
                })?;
        }
        *on_disk = OnDisk {
            seen: Some(Seen {
                bytes: image.to_vec(),
                id: FileId::UNKNOWN,
            }),
            unsynced: true,
        };
        // Some filesystems renumber a renamed file, so ask for it by name.
        let (bytes, metadata) = self
            .folder
            .read(&self.name, Access::Read)?
            .ok_or_else(disappeared)?;
        if bytes != image {
            return Err(changed());
        }
        on_disk.seen = Some(Seen {
            bytes,
            id: FileId::of(&metadata),
        });
        self.folder.sync()?;
        on_disk.unsynced = false;
        Ok(())
    }

    /// The lock at the path is the one this session holds. If the folder was
    /// moved aside, another fn64 may hold a lock of its own in the new one.
    pub fn require_lock_in_place(&self) -> io::Result<()> {
        let held = FileId::of(&self.lock.metadata()?);
        match fs::symlink_metadata(&self.lock_path) {
            Ok(metadata) if metadata.is_file() && held.may_be(FileId::of(&metadata)) => Ok(()),
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Err(io::Error::other(
                "the saves folder or its lock file was moved or replaced, so fn64 no longer \
                 writes there",
            )),
        }
    }

    /// The image's metadata, if this session has one on disk.
    fn require_unchanged(&self, on_disk: &OnDisk) -> io::Result<Option<Metadata>> {
        self.require_lock_in_place()?;
        match (
            &on_disk.seen,
            self.folder.read(&self.name, Access::Replace)?,
        ) {
            (None, None) => Ok(None),
            (None, Some(_)) => Err(appeared()),
            (Some(_), None) => Err(disappeared()),
            (Some(seen), Some((bytes, metadata))) => (seen.id.may_be(FileId::of(&metadata))
                && seen.bytes == bytes)
                .then_some(Some(metadata))
                .ok_or_else(changed),
        }
    }
}

fn file_name(path: &Path) -> &OsStr {
    path.file_name().expect("a save path names a file")
}

fn named(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

fn appeared() -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        "this file appeared while the game was running, so fn64 left it alone",
    )
}

fn disappeared() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        "this file disappeared while the game was running, so fn64 stopped writing it",
    )
}

fn changed() -> io::Error {
    io::Error::other(
        "another program changed this file while the game was running, so fn64 left it alone",
    )
}

/// Where a test can hold one session while another runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// The old image passed its checks and nothing is written yet.
    Checked,
    /// The new image is on disk and passed its checks; its rename is next.
    AboutToPublish,
}

#[cfg(not(test))]
fn reached(_: Step) {}

#[cfg(test)]
fn reached(step: Step) {
    tests::ON_STEP.with_borrow_mut(|on_step| {
        if let Some(on_step) = on_step {
            on_step(step);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::{
        sync::{Arc, Barrier},
        thread,
    };

    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    type OnStep = Box<dyn FnMut(Step)>;

    thread_local! {
        pub(super) static ON_STEP: RefCell<Option<OnStep>> = const { RefCell::new(None) };
    }

    /// Stop this thread's next write at `step`: arrive at `there`, then wait
    /// for `go`.
    #[cfg(unix)]
    fn pause_at(step: Step, there: &Arc<Barrier>, go: &Arc<Barrier>) {
        let (there, go) = (Arc::clone(there), Arc::clone(go));
        let mut done = false;
        ON_STEP.set(Some(Box::new(move |reached| {
            if reached == step && !done {
                done = true;
                there.wait();
                go.wait();
            }
        })));
    }

    fn image(value: u8) -> Vec<u8> {
        let mut image = fn64_runtime::ControllerPak::new().raw_image().to_vec();
        image[0x4000] = value;
        image
    }

    fn pak(saves: &Path) -> PathBuf {
        saves.join(format!("{SHA}.p1.mpk"))
    }

    #[cfg(unix)]
    fn value(path: &Path) -> u8 {
        let bytes = fs::read(path).unwrap();
        assert_eq!(bytes, image(bytes[0x4000]), "{}", path.display());
        bytes[0x4000]
    }

    fn names(saves: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(saves)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn only_pak_and_lock() -> [String; 2] {
        [format!("{SHA}.p1.mpk"), format!("{SHA}.p1.mpk.lock")]
    }

    /// Interleaving: A has checked its old folder and image and has written
    /// nothing. The folder is then moved aside and another put in its place,
    /// where B opens, saves, and stops with its next image checked and staged,
    /// just before the rename. A goes on and ends first; then B.
    ///
    /// With one stage name per pak and steps by path, A wrote its bytes into
    /// B's stage, and B published them.
    #[cfg(unix)]
    #[test]
    fn a_displaced_writer_never_reaches_the_other_sessions_write() {
        let root = tempfile::tempdir().unwrap();
        let (saves, aside) = (root.path().join("saves"), root.path().join("aside"));
        fs::create_dir(&saves).unwrap();
        let barrier = || Arc::new(Barrier::new(2));
        let (a_there, a_go, b_there, b_go) = (barrier(), barrier(), barrier(), barrier());

        let a = thread::spawn({
            let (saves, there, go) = (saves.clone(), Arc::clone(&a_there), Arc::clone(&a_go));
            move || {
                let (file, _) = ControllerPakFile::open(&saves, SHA).unwrap();
                file.write_image(&image(1)).unwrap();
                pause_at(Step::Checked, &there, &go);
                file.write_image(&image(2))
                    .map_err(|error| error.to_string())
            }
        });
        a_there.wait();
        fs::rename(&saves, &aside).unwrap();
        fs::create_dir(&saves).unwrap();
        fs::write(pak(&saves), image(90)).unwrap();
        let b = thread::spawn({
            let (saves, there, go) = (saves.clone(), Arc::clone(&b_there), Arc::clone(&b_go));
            move || {
                let (file, _) = ControllerPakFile::open(&saves, SHA).unwrap();
                file.write_image(&image(91)).unwrap();
                pause_at(Step::AboutToPublish, &there, &go);
                file.write_image(&image(92)).unwrap();
            }
        });
        b_there.wait();
        a_go.wait();
        let refused = a.join().unwrap().unwrap_err();
        assert!(refused.contains("moved or replaced"), "{refused}");
        assert_eq!(value(&pak(&saves)), 91, "B has not published yet");
        b_go.wait();
        b.join().unwrap();

        assert_eq!(value(&pak(&saves)), 92);
        assert_eq!(value(&pak(&aside)), 1);
        assert_eq!(names(&saves), only_pak_and_lock());
        assert_eq!(names(&aside), only_pak_and_lock());
    }

    /// Interleaving: the same stop, but only the lock file is replaced, so both
    /// sessions are in one folder. B's open clears away A's unfinished file.
    #[cfg(unix)]
    #[test]
    fn a_writer_whose_lock_was_replaced_publishes_nothing() {
        for stop in [Step::Checked, Step::AboutToPublish] {
            let root = tempfile::tempdir().unwrap();
            let saves = root.path().to_owned();
            let barrier = || Arc::new(Barrier::new(2));
            let (there, go) = (barrier(), barrier());
            let a = thread::spawn({
                let (saves, there, go) = (saves.clone(), Arc::clone(&there), Arc::clone(&go));
                move || {
                    let (file, _) = ControllerPakFile::open(&saves, SHA).unwrap();
                    file.write_image(&image(1)).unwrap();
                    pause_at(stop, &there, &go);
                    file.write_image(&image(2)).is_err()
                }
            });
            there.wait();
            fs::remove_file(saves.join(format!("{SHA}.p1.mpk.lock"))).unwrap();
            let (b, _) = ControllerPakFile::open(&saves, SHA).unwrap();
            b.write_image(&image(91)).unwrap();
            go.wait();
            assert!(a.join().unwrap(), "{stop:?}");
            assert_eq!(value(&pak(&saves)), 91, "{stop:?}");
            b.write_image(&image(92)).unwrap();
            assert_eq!(names(&saves), only_pak_and_lock(), "{stop:?}");
        }
    }

    /// Interleaving: another program makes the pak file after the last check
    /// that there is none.
    #[test]
    fn a_first_pak_never_replaces_one_that_just_appeared() {
        let saves = tempfile::tempdir().unwrap();
        let path = pak(saves.path());
        let (file, _) = ControllerPakFile::open(saves.path(), SHA).unwrap();
        ON_STEP.set(Some(Box::new({
            let path = path.clone();
            move |step| {
                if step == Step::AboutToPublish {
                    fs::write(&path, b"theirs").unwrap();
                }
            }
        })));
        let error = file.write_image(&image(1)).unwrap_err();
        ON_STEP.set(None);
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&path).unwrap(), b"theirs");
        assert_eq!(names(saves.path()), only_pak_and_lock());
    }

    /// Interleaving: the process stops with the first image written and not yet
    /// named. The next start finds no pak rather than an empty one.
    #[test]
    fn an_interrupted_first_pak_leaves_no_pak() {
        let saves = tempfile::tempdir().unwrap();
        let path = pak(saves.path());
        let (file, _) = ControllerPakFile::open(saves.path(), SHA).unwrap();
        ON_STEP.set(Some(Box::new({
            let path = path.clone();
            move |step| {
                assert!(!path.exists());
                if step == Step::AboutToPublish {
                    std::panic::resume_unwind(Box::new("stopped"));
                }
            }
        })));
        let stopped =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| file.write_image(&image(1))));
        ON_STEP.set(None);
        assert!(stopped.is_err());
        assert!(!path.exists());
    }

    #[test]
    fn a_missing_folder_is_not_made() {
        let root = tempfile::tempdir().unwrap();
        let saves = root.path().join("profile/saves");
        let error = ControllerPakFile::open(&saves, SHA).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(
            error.to_string().contains("saves folder is missing"),
            "{error}"
        );
        assert!(names(root.path()).is_empty());
    }
}
