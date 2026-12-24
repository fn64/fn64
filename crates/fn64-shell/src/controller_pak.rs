//! The player's port 1 Controller Pak file, and the copies kept of it.
//!
//! The app writes the pak back after every field that changed it, so one save
//! in a game is many file writes and a crash can leave the file half-written.
//! Copies live in `<saves_dir>/<sha256>.p1.copies/`:
//!
//! - `session-<n>.mpk`: the file as it was before this session first replaced
//!   it. The last [`SESSION_COPIES`] that differ are kept.
//! - `before-last-save.mpk`: the file as it was before the latest burst of
//!   writes.
//! - `before-last-save-earlier-session.mpk`: what `before-last-save.mpk` held
//!   when this session first replaced the file. After a crash in the middle of
//!   a save this is the last good pak, and this session's own saves do not
//!   replace it.
//!
//! That is at most seven copies, and one more while it is being written: 256 KiB
//! for a standard pak. The pak itself, its next image and a save state's backup
//! of it are not in that count. A copy is written, read back and compared before
//! anything it replaces goes, and a copy that fails keeps the pak file as it is.
//! A file with any other name in there is not fn64's and stays.
//!
//! A new pak is first written as it was formatted, so that image is kept too.

use std::cell::RefCell;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use fn64_boot_harness::pinned_dir::{Access, PinnedDir, Staged};
use fn64_runtime::{Cycles, EmulatedInstant};

use crate::save_states::{SaveStateBoard, Warning};

const SESSION_COPIES: usize = 5;

/// Emulated time without a write that ends a burst. No source says how long a
/// game may pause inside one save. Ending a burst too early keeps a
/// half-written pak as the copy; too late only keeps an older complete one. So
/// this is longer than the half second a pak swap waits, and still shorter
/// than a player needs to save twice.
const BURST_END: Cycles = Cycles::new(2 * fn64_runtime::CPU_CLOCK_HZ);

const BEFORE_LAST_SAVE: &str = "before-last-save.mpk";
const BEFORE_LAST_SAVE_EARLIER_SESSION: &str = "before-last-save-earlier-session.mpk";

/// What port 1 gets in a session whose Controller Pak is turned on.
pub enum PortOnePak {
    Mounted(ControllerPakFile, fn64_runtime::ControllerPak),
    /// The pak file cannot be used and is left alone. The player reads
    /// `warning`; `detail`, for the log, names the file.
    PlayWithout {
        warning: &'static str,
        detail: String,
    },
}

/// What the player reads for as long as the pak file refuses the game's
/// changes. They are lost at exit, so this must not time out.
const NOT_SAVING: &str =
    "fn64 can't save this game's Controller Pak. If you quit now, new saves are lost.";
const SAVING_AGAIN: &str = "This game's Controller Pak is saved to disk again.";

/// Tells the player when the pak file stops taking the game's changes, and when
/// it takes them again.
#[derive(Default)]
pub struct FlushWatch {
    failing: bool,
    /// The player asked to leave and was told where the unsaved pak is.
    told: bool,
}

impl FlushWatch {
    pub fn note(&mut self, flush: io::Result<()>, board: &SaveStateBoard) {
        match flush {
            Err(error) if !self.failing => {
                eprintln!("[fn64-shell] ERROR: Controller Pak flush failed: {error}");
                board.warn(Warning::PakNotSaving, NOT_SAVING);
                self.failing = true;
            }
            Ok(()) if self.failing => {
                board.clear_warning(Warning::PakNotSaving);
                board.clear_warning(Warning::PakRescued);
                board.post(SAVING_AGAIN.to_owned(), false);
                (self.failing, self.told) = (false, false);
            }
            _ => {}
        }
    }

    /// The player wants to leave. Store the pak, or else put its changes
    /// somewhere the player can find them. Returns whether the game may end:
    /// not before the player could read where that is.
    pub fn before_quit(&mut self, file: &ControllerPakFile, board: &SaveStateBoard) -> bool {
        let flush = file.flush_port_one();
        // Before anything is logged: a log that blocks must not cost the copy.
        let rescued = flush.is_err().then(|| file.rescue());
        self.note(flush, board);
        let Some(rescued) = rescued else {
            return true;
        };
        let text = match rescued {
            Ok(path) => format!(
                "fn64 can't save this game's Controller Pak. A copy with your new saves is in \
                 {}. Close again to quit.",
                path.display()
            ),
            Err(error) => {
                eprintln!("[fn64-shell] ERROR: no Controller Pak recovery copy: {error}");
                "fn64 can't save this game's Controller Pak, and couldn't put a copy anywhere \
                 else. Close again to quit without the new saves."
                    .to_owned()
            }
        };
        board.clear_warning(Warning::PakNotSaving);
        board.warn(Warning::PakRescued, text);
        std::mem::replace(&mut self.told, true)
    }
}

/// Open the player's pak. A match cannot start without the pak the players
/// agreed on, so there a file that cannot be used is the error to report.
pub fn open_for_session(
    saves_dir: &Path,
    rom_sha256: &str,
    is_match: bool,
) -> Result<PortOnePak, String> {
    let error = match ControllerPakFile::open(saves_dir, rom_sha256) {
        Ok((file, pak)) => return Ok(PortOnePak::Mounted(file, pak)),
        Err(error) => error,
    };
    let in_use = error.kind() == io::ErrorKind::WouldBlock;
    if is_match {
        return Err(if in_use {
            format!("another copy of fn64 is using the Controller Pak this match needs. {error}")
        } else {
            format!("this match needs a Controller Pak file that fn64 can't use. {error}")
        });
    }
    let warning = match error.kind() {
        io::ErrorKind::WouldBlock => {
            "Playing without a Controller Pak: another copy of fn64 is using this game's."
        }
        io::ErrorKind::PermissionDenied => {
            "Playing without a Controller Pak: fn64 isn't allowed to change this game's pak file."
        }
        io::ErrorKind::InvalidInput => {
            "Playing without a Controller Pak: this game's pak file is a link, or not a file."
        }
        io::ErrorKind::InvalidData => {
            "Playing without a Controller Pak: this game's pak file is empty or damaged."
        }
        io::ErrorKind::NotFound => {
            "Playing without a Controller Pak: fn64 can't find your saves folder."
        }
        _ => "Playing without a Controller Pak: fn64 can't open this game's pak file.",
    };
    Ok(PortOnePak::PlayWithout {
        warning,
        detail: error.to_string(),
    })
}

/// What a starting game finds in port 1. `file` is where the pak is kept.
#[derive(Default)]
pub struct StartingPak {
    pub file: Option<ControllerPakFile>,
    pub pak: Option<fn64_runtime::ControllerPak>,
    pub warning: Option<&'static str>,
}

/// A capture plays with a blank pak and leaves the player's alone.
pub fn at_game_start(
    enabled: bool,
    capture: bool,
    saves_dir: &Path,
    rom_sha256: &str,
    is_match: bool,
) -> Result<StartingPak, String> {
    if !enabled {
        return Ok(StartingPak::default());
    }
    if capture {
        return Ok(StartingPak {
            pak: Some(fn64_runtime::ControllerPak::new()),
            ..StartingPak::default()
        });
    }
    Ok(match open_for_session(saves_dir, rom_sha256, is_match)? {
        PortOnePak::Mounted(file, pak) => StartingPak {
            file: Some(file),
            pak: Some(pak),
            warning: None,
        },
        PortOnePak::PlayWithout { warning, detail } => {
            eprintln!("[fn64-shell] {warning} The file was left as it is. {detail}");
            StartingPak {
                warning: Some(warning),
                ..StartingPak::default()
            }
        }
    })
}

/// Which copies the next replacement of the pak file still owes.
struct Owed {
    session_start: bool,
    before_save: bool,
    /// When the game last had changes to store, stored or not. A failing disk
    /// must not look like a quiet game.
    last_write: Option<EmulatedInstant>,
}

/// The open pak file. It holds the exclusive writer lock, which also covers
/// the copies.
pub struct ControllerPakFile {
    file: fn64_boot_harness::controller_pak_file::ControllerPakFile,
    formatted: Box<[u8]>,
    /// The copies' folder, in the pak's.
    copies: OsString,
    read_back: ReadBack,
    owed: RefCell<Owed>,
    /// Where [`Self::rescue`] may put a copy, best first.
    recovery: [PathBuf; 2],
    /// The folder and name of the last copy it made, and what that held.
    rescued: RefCell<Option<(PathBuf, OsString, Vec<u8>)>>,
}

/// Reads a finished copy back before it gets its name. Tests make it fail.
type ReadBack = fn(&Staged) -> io::Result<Vec<u8>>;

impl ControllerPakFile {
    pub fn open(
        saves_dir: &Path,
        rom_sha256: &str,
    ) -> io::Result<(Self, fn64_runtime::ControllerPak)> {
        let (file, pak) =
            fn64_boot_harness::controller_pak_file::ControllerPakFile::open(saves_dir, rom_sha256)?;
        let copies = Path::new(file.name()).with_extension("copies").into();
        Ok((
            Self {
                file,
                formatted: pak.raw_image().into(),
                copies,
                read_back: Staged::read,
                recovery: [
                    saves_dir.with_file_name("recovered"),
                    std::env::temp_dir().join("fn64-recovered"),
                ],
                owed: RefCell::new(Owed {
                    session_start: true,
                    before_save: true,
                    last_write: None,
                }),
                rescued: RefCell::new(None),
            },
            pak,
        ))
    }

    pub fn flush_port_one(&self) -> io::Result<()> {
        let now = fn64_abi::emulated_now();
        fn64_abi::flush_controller_pak(0, |image| self.write_image_at(image, now))
    }

    #[cfg(test)]
    pub fn path(&self) -> &Path {
        self.file.path()
    }

    pub fn name(&self) -> &OsStr {
        self.file.name()
    }

    /// See [`fn64_boot_harness::controller_pak_file::ControllerPakFile::folder`].
    pub fn folder(&self) -> &PinnedDir {
        self.file.folder()
    }

    /// See [`fn64_boot_harness::controller_pak_file::ControllerPakFile::read_image`].
    pub fn read_image(&self) -> io::Result<Option<Vec<u8>>> {
        self.file.read_image()
    }

    pub fn write_image(&self, image: &[u8]) -> io::Result<()> {
        self.write_image_at(image, fn64_abi::emulated_now())
    }

    fn write_image_at(&self, image: &[u8], now: EmulatedInstant) -> io::Result<()> {
        let mut owed = self.owed.borrow_mut();
        owed.before_save |= starts_burst(owed.last_write, now);
        owed.last_write = Some(now);

        let current = match self.file.read_image()? {
            Some(current) => current,
            None => {
                self.file.write_image(&self.formatted)?;
                self.formatted.to_vec()
            }
        };
        if current != image && (owed.session_start || owed.before_save) {
            let copies = Copies::open(&self.file, &self.copies, self.read_back)?;
            if owed.session_start {
                copies.keep_session_start(&current)?;
                owed.session_start = false;
            }
            if owed.before_save {
                copies.keep_before_save(&current)?;
                owed.before_save = false;
            }
        }
        self.file.write_image(image)
    }

    /// The last flush of a session. Changes the pak file refuses are put in a
    /// recovery copy, and the error says where.
    pub fn flush_or_rescue(&self) -> Result<(), String> {
        let Err(error) = self.flush_port_one() else {
            return Ok(());
        };
        Err(match self.rescue() {
            Ok(path) => format!(
                "{error}; a copy with the unsaved changes is {}",
                path.display()
            ),
            Err(second) => format!("{error}; nor could a recovery copy be made: {second}"),
        })
    }

    /// Copy the pak with its unsaved changes to a folder of its own, beside the
    /// saves folder or else in the system's folder for temporary files.
    fn rescue(&self) -> io::Result<PathBuf> {
        let mut unsaved = None;
        // Refusing the image keeps it marked as unsaved.
        let _ = fn64_abi::flush_controller_pak(0, |image| {
            unsaved = Some(image.to_vec());
            Err(io::Error::other("only copied"))
        });
        let image = unsaved.ok_or_else(|| io::Error::other("the pak has no unsaved changes"))?;
        self.rescue_to(&self.recovery, &image, SystemTime::now())
    }

    fn rescue_to(&self, folders: &[PathBuf], image: &[u8], now: SystemTime) -> io::Result<PathBuf> {
        let mut rescued = self.rescued.borrow_mut();
        // Reported at the end, and only if no copy could be made.
        let mut failures = Vec::new();
        if let Some((folder, name, held)) = &mut *rescued {
            let path = folder.join(&*name);
            match self.update_rescued(folder, name, held, image) {
                Ok(()) => {
                    *held = image.to_vec();
                    return Ok(path);
                }
                Err(error) => failures.push(annotate("cannot update", &path, &error).to_string()),
            }
        }
        let pak = Path::new(self.name());
        let second = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let name = OsString::from(format!(
            "{}.unsaved-{second}.mpk",
            pak.with_extension("").display()
        ));
        for path in folders {
            let copied = (|| {
                // Not `create_dir_all`: a profile that is gone stays gone.
                match fs::create_dir(path) {
                    Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
                        return Err(error)
                    }
                    _ => {}
                }
                let folder = PinnedDir::open(path)?;
                self.stage_checked(&folder, &name, image)?.install(&name)?;
                folder.sync()
            })();
            match copied {
                Ok(()) => {
                    *rescued = Some((path.clone(), name.clone(), image.to_vec()));
                    return Ok(path.join(name));
                }
                Err(error) => failures.push(annotate("cannot copy to", path, &error).to_string()),
            }
        }
        Err(io::Error::other(failures.join("; ")))
    }

    /// Make the copy at the path the player read hold `image`. Anything there
    /// that is not that copy stays, and is an error.
    fn update_rescued(
        &self,
        folder: &Path,
        name: &OsStr,
        held: &[u8],
        image: &[u8],
    ) -> io::Result<()> {
        let folder = PinnedDir::open(folder)?;
        let found = folder.read(name, Access::Read)?.map(|(bytes, _)| bytes);
        if found.as_deref() == Some(image) {
            return Ok(());
        }
        self.stage_checked(&folder, name, image)?
            .publish(name, found.is_some().then_some(held))?;
        folder.sync()
    }

    fn stage_checked(&self, dir: &PinnedDir, name: &OsStr, image: &[u8]) -> io::Result<Staged> {
        stage_checked(dir, name, image, self.read_back)
    }
}

/// Time that ran backward, as after loading a save state, ends a burst too.
fn starts_burst(last_write: Option<EmulatedInstant>, now: EmulatedInstant) -> bool {
    last_write.is_none_or(|last| {
        now.checked_duration_since(last)
            .is_none_or(|quiet| quiet >= BURST_END)
    })
}

/// A finished file with `image`, once it has read back.
fn stage_checked(
    dir: &PinnedDir,
    name: &OsStr,
    image: &[u8],
    read_back: ReadBack,
) -> io::Result<Staged> {
    let staged = dir.stage(name, image, None)?;
    if read_back(&staged)? != image {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the copy does not match",
        ));
    }
    Ok(staged)
}

/// The folder of copies, held open for one write of `pak`.
struct Copies<'a> {
    pak: &'a fn64_boot_harness::controller_pak_file::ControllerPakFile,
    dir: PinnedDir,
    read_back: ReadBack,
}

impl<'a> Copies<'a> {
    fn open(
        pak: &'a fn64_boot_harness::controller_pak_file::ControllerPakFile,
        name: &OsStr,
        read_back: ReadBack,
    ) -> io::Result<Self> {
        let saves = pak.folder();
        let open = || {
            saves
                .subdir(name)
                .map_err(|error| annotate("cannot use", &saves.path().join(name), &error))
        };
        let dir = match open()? {
            Some(dir) => dir,
            None => {
                saves.create_subdir(name)?;
                saves.sync()?;
                open()?.ok_or_else(|| io::Error::other("the folder of copies disappeared"))?
            }
        };
        Ok(Self {
            pak,
            dir,
            read_back,
        })
    }

    /// Keep the file an earlier session left, and the copy from before that
    /// session's last save.
    fn keep_session_start(&self, image: &[u8]) -> io::Result<()> {
        // First what an interrupted session left behind, so that there is room.
        self.pak.require_lock_in_place()?;
        self.dir.remove_stages(is_copy_name)?;
        self.prune()?;
        let newest = self.session_copies()?.last().copied();
        let held = match newest {
            Some(number) => self.read(&session_name(number))?,
            None => None,
        };
        if held.as_deref() != Some(image) {
            self.add_session_copy(image, newest.unwrap_or(0))?;
            self.prune()?;
        }

        // The same bytes mean this session already moved it, or the last one
        // ended before it changed anything.
        let before = self.read(BEFORE_LAST_SAVE)?;
        if let Some(bytes) = before.filter(|bytes| bytes != image) {
            self.publish(&bytes, BEFORE_LAST_SAVE_EARLIER_SESSION)?;
        }
        Ok(())
    }

    /// Give `image` the next number after `newest` that no file has.
    fn add_session_copy(&self, image: &[u8], newest: u32) -> io::Result<()> {
        let mut number = newest;
        loop {
            number = number
                .checked_add(1)
                .ok_or_else(|| io::Error::other("no number is left for another copy"))?;
            let name = session_name(number);
            let added = self
                .stage(image, &name)
                .and_then(|staged| staged.install(OsStr::new(&name)));
            match added {
                // A name fn64 does not give can still be taken, as in capitals.
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(self.annotate("cannot copy to", &name, &error)),
                Ok(()) => return self.dir.sync(),
            }
        }
    }

    fn keep_before_save(&self, image: &[u8]) -> io::Result<()> {
        self.publish(image, BEFORE_LAST_SAVE)
    }

    /// Drop every session copy with a newer twin, then the oldest above the
    /// limit.
    fn prune(&self) -> io::Result<()> {
        let mut kept: Vec<Vec<u8>> = Vec::new();
        for number in self.session_copies()?.into_iter().rev() {
            let name = session_name(number);
            let Some(image) = self.read(&name)? else {
                continue;
            };
            if kept.len() == SESSION_COPIES || kept.contains(&image) {
                self.pak
                    .require_lock_in_place()
                    .and_then(|()| self.dir.remove(OsStr::new(&name)))
                    .map_err(|error| self.annotate("cannot remove an old copy", &name, &error))?;
            } else {
                kept.push(image);
            }
        }
        Ok(())
    }

    /// The number of every session copy, oldest first.
    fn session_copies(&self) -> io::Result<Vec<u32>> {
        let mut numbers: Vec<u32> = self
            .dir
            .names()?
            .iter()
            .filter_map(|name| session_number(name))
            .collect();
        numbers.sort_unstable();
        Ok(numbers)
    }

    fn read(&self, name: &str) -> io::Result<Option<Vec<u8>>> {
        let name_on_disk = OsStr::new(name);
        Ok(self
            .dir
            .require_spelling(name_on_disk)
            .and_then(|()| self.dir.read(name_on_disk, Access::Read))
            .map_err(|error| self.annotate("cannot read", name, &error))?
            .map(|(bytes, _)| bytes))
    }

    /// Make `name` hold `image`, durably, once a copy of it has read back.
    fn publish(&self, image: &[u8], name: &str) -> io::Result<()> {
        let older = self.read(name)?;
        if older.as_deref() != Some(image) {
            self.stage(image, name)
                .and_then(|staged| staged.publish(OsStr::new(name), older.as_deref()))
                .map_err(|error| self.annotate("cannot copy to", name, &error))?;
        }
        self.dir.sync()
    }

    /// A finished copy without its name. Interleaving: this session read the pak
    /// and stopped here; its lock file was replaced, and another session took
    /// that lock and made copies of its own. Only the lock tells that `image` is
    /// now older than what the copy would replace.
    fn stage(&self, image: &[u8], name: &str) -> io::Result<Staged> {
        let staged = stage_checked(&self.dir, OsStr::new(name), image, self.read_back)?;
        self.pak.require_lock_in_place()?;
        Ok(staged)
    }

    fn annotate(&self, action: &str, name: &str, error: &io::Error) -> io::Error {
        annotate(action, &self.dir.path().join(name), error)
    }
}

fn session_name(number: u32) -> String {
    format!("session-{number:08}.mpk")
}

/// The number in a name [`session_name`] gives. A player's own file with a
/// similar name is no copy of fn64's.
fn session_number(name: &OsStr) -> Option<u32> {
    let number: u32 = name
        .to_str()?
        .strip_prefix("session-")?
        .strip_suffix(".mpk")?
        .parse()
        .ok()?;
    (number != 0 && name == session_name(number).as_str()).then_some(number)
}

fn is_copy_name(name: &OsStr) -> bool {
    name == BEFORE_LAST_SAVE
        || name == BEFORE_LAST_SAVE_EARLIER_SESSION
        || session_number(name).is_some()
}

fn annotate(action: &str, path: &Path, error: &io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("{action} {}: {error}", path.display()),
    )
}

#[cfg(test)]
#[path = "controller_pak/tests.rs"]
pub(crate) mod tests;
