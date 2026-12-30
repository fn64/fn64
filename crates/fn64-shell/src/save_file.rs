//! Where a ROM's save file lives: SHA-256 keyed with one-time legacy migration.
//!
//! Saves live at `<saves_dir>/<normalized_rom_sha256>.sav` so renaming,
//! relinking, or importing a ROM through an archive never silently abandons a
//! player's save file (Opus F5). On first boot after upgrading from older
//! `<stem>.sav` files, [`prepare_save_path`] performs a one-time atomic
//! no-clobber migration from `<saves_dir>/<stem>.sav` to
//! `<saves_dir>/<sha256>.sav`.
//!
//! A Controller Pak is a raw bank image at `<saves_dir>/<sha256>.p1.mpk`.
//! The shell flushes dirty bytes at guest pump boundaries and on exit. The
//! separate writer lock survives atomic image replacement. Copies of the image
//! are kept beside it: see [`crate::controller_pak`].

use std::cell::Cell;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use fn64_boot_harness::CartridgeSaveChip;

use crate::leave::Read;
use crate::save_states::{SaveStateBoard, Warning};
#[cfg_attr(not(any(fn64_game_linked, fn64_runtime_rom, test)), allow(unused_imports))]
pub use crate::controller_pak::ControllerPakFile;
#[cfg_attr(not(any(fn64_game_linked, fn64_runtime_rom, test)), allow(unused_imports))]
pub use fn64_boot_harness::save_file::save_path_for_sha;
#[cfg_attr(not(any(fn64_game_linked, fn64_runtime_rom, test)), allow(unused_imports))]
pub(crate) use fn64_boot_harness::save_file::{flush_save_storage_at_exit, sync_dir, write_atomic};

/// Size of the legacy hard-coded 256 Kbit banked SRAM save file (32 KiB).
const LEGACY_SRAM_BYTES: u64 = 32 * 1024;

/// The saves directory: `<data_dir>/fn64/saves`, or `.fn64/saves` under the
/// current directory when the platform reports no data dir (an unusual or
/// headless host).
pub fn saves_dir(data_dir: Option<PathBuf>) -> PathBuf {
    data_dir
        .map(|dir| dir.join("fn64").join("saves"))
        .unwrap_or_else(|| PathBuf::from(".fn64").join("saves"))
}

/// Ensure `path` exists and launch the host OS file manager to reveal it.
/// Shared by "Open Texture Folder" and "Show Save Files".
pub(crate) fn open_folder_with_command(
    path: &Path,
    opener: &mut std::process::Command,
) -> Result<std::process::Child, String> {
    std::fs::create_dir_all(path).map_err(|err| format!("Cannot create folder. {err}"))?;
    opener
        .arg(path)
        .spawn()
        .map_err(|_| "Cannot open this folder. Use Copy Path to open it manually.".into())
}

/// Open `path` in the host OS file manager (`open`, `explorer.exe`, or `xdg-open`),
/// reaping the spawned launcher process on a detached helper thread so repeated
/// reveals never leave Unix zombie processes behind.
pub(crate) fn open_folder_in_os(path: &Path) -> Result<(), String> {
    let opener = if cfg!(target_os = "macos") {
        "/usr/bin/open"
    } else if cfg!(windows) {
        "explorer.exe"
    } else {
        "xdg-open"
    };
    let mut child = open_folder_with_command(path, &mut std::process::Command::new(opener))?;
    let _ = std::thread::Builder::new()
        .name("open-folder-reap".into())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}

/// Legacy file-stem save path (`<saves_dir>/<rom-file-stem>.sav`), retained
/// solely as the one-time migration source for [`prepare_save_path`].
pub fn legacy_save_path_for_rom(saves_dir: &Path, rom_path: &Path) -> PathBuf {
    let stem = rom_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "rom".to_string());
    saves_dir.join(format!("{stem}.sav"))
}

/// Runtime ROMs use only the digest key. Legacy stem migration is exclusive
/// to the linked runner, which holds both locks while moving the save.
#[derive(Debug)]
pub struct SavePaths {
    pub cartridge: PathBuf,
}

impl SavePaths {
    pub fn new(dir: &Path, sha: &str) -> Self {
        Self {
            cartridge: save_path_for_sha(dir, sha),
        }
    }

    pub fn pak(&self, port: u8) -> PathBuf {
        self.cartridge.with_extension(format!("p{port}.mpk"))
    }
}

/// Read the exact bytes to mount, with no migration, padding or creation.
/// The caller supplies the open handle so confined profiles stay pinned.
pub fn mounted_image(
    file: io::Result<fs::File>,
    chip: fn64_runtime::SaveType,
) -> io::Result<Option<Vec<u8>>> {
    use std::io::Read as _;
    let file = match file {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let len = chip.byte_len();
    let mut bytes = Vec::new();
    file.take(len as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() != len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected {len} bytes for {chip:?}. Check save-type in fn64.toml"),
        ));
    }
    Ok(Some(bytes))
}

#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
pub fn resolved_chip(
    config: &crate::cli::ConfigLocation,
    sha: &str,
    image: impl FnOnce() -> io::Result<Vec<u8>>,
) -> io::Result<CartridgeSaveChip> {
    if let Some(value) = config.saved_game_setting(sha, "save-type")? {
        return value
            .as_str()
            .and_then(fn64_boot_harness::parse_save_chip)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid save-type in fn64.toml")
            });
    }
    let prepared = fn64_session::PreparedRom::discover(&image()?, Default::default())
        .map_err(io::Error::other)?;
    Ok(crate::title::inferred_save_chip(&prepared))
}

/// A cartridge save without a writable file. Clean exit attempts rescue.
pub struct VolatileSave {
    memory: fn64_runtime::InMemorySaveStorage,
    used: Rc<Cell<bool>>,
}

impl VolatileSave {
    /// The second value turns `true` once the game has stored something.
    pub fn new(save_type: fn64_runtime::SaveType) -> (Self, Rc<Cell<bool>>) {
        let used = Rc::new(Cell::new(false));
        let memory = fn64_runtime::InMemorySaveStorage::for_device(save_type);
        let save = Self {
            memory,
            used: used.clone(),
        };
        (save, used)
    }
}

impl fn64_runtime::SaveStorage for VolatileSave {
    fn len(&self) -> usize {
        self.memory.len()
    }

    fn read_into(&mut self, offset: usize, buf: &mut [u8]) {
        self.memory.read_into(offset, buf);
    }

    fn write_from(&mut self, offset: usize, data: &[u8]) {
        self.used.set(true);
        self.memory.write_from(offset, data);
    }
}

/// Tells a player who wants to leave that the cartridge save would be lost.
#[derive(Default)]
pub struct CartridgeWatch {
    /// Whether a [`VolatileSave`] holds anything.
    volatile: Option<Rc<Cell<bool>>>,
    /// Whether the save file lacks something: see
    /// [`crate::cartridge_file::CartridgeFile::behind`].
    behind: Option<Rc<Cell<bool>>>,
    /// The player has been told that it does.
    told: bool,
}

impl CartridgeWatch {
    /// The game plays with a [`VolatileSave`], and `used` is its second value.
    pub fn is_volatile(&mut self, used: Rc<Cell<bool>>, board: &SaveStateBoard) {
        self.volatile = Some(used);
        board.warn(
            Warning::CartridgeNotSaving,
            "fn64 can't use this game's save file. What you save is lost when you quit.",
        );
    }

    pub fn has_file(&mut self, behind: Rc<Cell<bool>>) {
        self.behind = Some(behind);
    }

    /// Between two fields: say it when the file stops taking the game's saves,
    /// and when it has them all again.
    pub fn note(&mut self, board: &SaveStateBoard) {
        let Some(behind) = self.behind.as_ref().map(|behind| behind.get()) else {
            return;
        };
        if behind == self.told {
            return;
        }
        self.told = behind;
        if behind {
            board.warn(
                Warning::CartridgeNotSaving,
                "fn64 can't write this game's save file to disk. If you quit now, new saves are \
                 lost.",
            );
        } else {
            board.clear_warning(Warning::CartridgeNotSaving);
            board.post(
                "This game's save file is written to disk again.".to_owned(),
                false,
            );
        }
    }

    /// The game has written something that its storage does not hold yet.
    pub fn note_write(&mut self) {
        if let Some(used) = &self.volatile {
            used.set(true);
        }
    }

    /// `flush` is what storing the save just came to. Returns whether the game
    /// may end: not before the player has `read` that it is not stored.
    pub fn before_quit(
        &mut self,
        flush: io::Result<()>,
        board: &SaveStateBoard,
        read: &Read,
    ) -> bool {
        let text = match (flush, &self.volatile) {
            (Err(error), _) => {
                eprintln!("[fn64-shell] ERROR: cartridge save flush failed: {error}");
                self.told = true;
                "fn64 can't write this game's save file to disk. Close again to quit without the \
                 new saves."
            }
            // Its flush has nothing to store and always works.
            (Ok(()), Some(used)) if used.get() => {
                "fn64 can't use this game's save file, so your saves are only in memory. Leave \
                 again to quit without them."
            }
            (Ok(()), Some(_)) => return true,
            (Ok(()), None) => {
                self.told = false;
                board.clear_warning(Warning::CartridgeNotSaving);
                return true;
            }
        };
        board.warn_leaving(Warning::CartridgeNotSaving, text, read)
    }
}

/// Result of resolving and migrating a save file path before opening it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SavePathOutcome {
    /// `<sha256>.sav` already existed and was left untouched.
    Existing(PathBuf),
    /// One-time migration moved `from` (`<stem>.sav`) into `to` (`<sha256>.sav`).
    Migrated { from: PathBuf, to: PathBuf },
    /// Neither `<sha256>.sav` nor a legacy `<stem>.sav` existed; caller opens a fresh file.
    Fresh(PathBuf),
}

impl SavePathOutcome {
    pub fn path(&self) -> &Path {
        match self {
            Self::Existing(p) | Self::Fresh(p) => p,
            Self::Migrated { to, .. } => to,
        }
    }
}

/// Atomically install `tmp` at `dst` without overwriting an existing `dst`.
///
/// Returns `Ok(true)` when `tmp` became `dst` (caller must not delete `tmp`),
/// or `Ok(false)` when `dst` already existed (this helper deletes `tmp` and
/// leaves `dst` completely untouched). Uses `renamex_np(RENAME_EXCL)` on macOS
/// and `renameat2(RENAME_NOREPLACE)` on Linux so two racing processes can never
/// clobber an existing file.
pub(crate) fn install_file_no_clobber(tmp: &Path, dst: &Path) -> io::Result<bool> {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let src = CString::new(tmp.as_os_str().as_bytes()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "temp path contains NUL byte")
        })?;
        let target = CString::new(dst.as_os_str().as_bytes()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "dest path contains NUL byte")
        })?;
        let rc = unsafe { libc::renamex_np(src.as_ptr(), target.as_ptr(), libc::RENAME_EXCL) };
        if rc == 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::AlreadyExists {
            let _ = fs::remove_file(tmp);
            return Ok(false);
        }
        // Some filesystems (e.g. FAT32/ExFAT) return ENOTSUP for RENAME_EXCL;
        // fall through to `create_new` below.
        if err.raw_os_error() != Some(libc::ENOTSUP) {
            let _ = fs::remove_file(tmp);
            return Err(err);
        }
    }

    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let src = CString::new(tmp.as_os_str().as_bytes()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "temp path contains NUL byte")
        })?;
        let target = CString::new(dst.as_os_str().as_bytes()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "dest path contains NUL byte")
        })?;
        let rc = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                src.as_ptr(),
                libc::AT_FDCWD,
                target.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if rc == 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::AlreadyExists {
            let _ = fs::remove_file(tmp);
            return Ok(false);
        }
        if err.raw_os_error() != Some(libc::EINVAL) && err.raw_os_error() != Some(libc::ENOSYS) {
            let _ = fs::remove_file(tmp);
            return Err(err);
        }
    }

    // Kernel-enforced O_CREAT | O_EXCL fallback when atomic no-replace rename
    // is unsupported by the host OS or underlying filesystem: never clobbers an
    // existing `dst`.
    let bytes = fs::read(tmp)?;
    match OpenOptions::new().write(true).create_new(true).open(dst) {
        Ok(mut f) => {
            let write_res = f.write_all(&bytes).and_then(|()| f.sync_all());
            let _ = fs::remove_file(tmp);
            if let Err(err) = write_res {
                let _ = fs::remove_file(dst);
                return Err(err);
            }
            Ok(true)
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(tmp);
            Ok(false)
        }
        Err(err) => {
            let _ = fs::remove_file(tmp);
            Err(err)
        }
    }
}

/// The legacy save that [`prepare_save_path`] would migrate now, if any.
pub fn legacy_save_to_migrate(
    saves_dir: &Path,
    rom_sha256: &str,
    legacy_rom_path: Option<&Path>,
    save_chip: CartridgeSaveChip,
) -> io::Result<Option<PathBuf>> {
    let sha_path = save_path_for_sha(saves_dir, rom_sha256);
    if sha_path.try_exists()? {
        return Ok(None);
    }
    let Some(rom_path) = legacy_rom_path else {
        return Ok(None);
    };
    let legacy_path = legacy_save_path_for_rom(saves_dir, rom_path);
    if legacy_path == sha_path || !legacy_path.is_file() {
        return Ok(None);
    }
    if save_chip != CartridgeSaveChip::SramBanked {
        eprintln!(
            "[fn64-shell] WARNING: skipping legacy SRAM save migration from {} because this \
             title declares {save_chip:?} (leaving legacy file untouched)",
            legacy_path.display()
        );
        return Ok(None);
    }
    let legacy_len = fs::metadata(&legacy_path)?.len();
    if legacy_len != LEGACY_SRAM_BYTES {
        eprintln!(
            "[fn64-shell] WARNING: skipping legacy save migration from {} (expected {} bytes \
             for 32 KiB SRAM, found {} bytes; leaving legacy file untouched)",
            legacy_path.display(),
            LEGACY_SRAM_BYTES,
            legacy_len
        );
        return Ok(None);
    }
    Ok(Some(legacy_path))
}

/// Resolve `<saves_dir>/<rom_sha256>.sav`, migrating `<saves_dir>/<stem>.sav`
/// once if and only if the SHA-keyed save does not already exist AND the legacy
/// save matches the old 32 KiB banked SRAM format for a `SramBanked` title.
///
/// Uses an atomic no-clobber hard-link + unlink on filesystems that support
/// hard links, falling back to temp-copy + `sync_all` + kernel-enforced
/// no-clobber install (`renamex_np(RENAME_EXCL)` / `renameat2(RENAME_NOREPLACE)`
/// / `O_CREAT|O_EXCL`) + directory fsync so a concurrent process never loses or
/// overwrites an existing SHA-keyed save.
pub fn prepare_save_path(
    saves_dir: &Path,
    rom_sha256: &str,
    legacy_rom_path: Option<&Path>,
    save_chip: CartridgeSaveChip,
) -> io::Result<SavePathOutcome> {
    let sha_path = save_path_for_sha(saves_dir, rom_sha256);
    let legacy = legacy_save_to_migrate(saves_dir, rom_sha256, legacy_rom_path, save_chip)?;
    let Some(legacy_path) = legacy else {
        return Ok(if sha_path.try_exists()? {
            SavePathOutcome::Existing(sha_path)
        } else {
            SavePathOutcome::Fresh(sha_path)
        });
    };
    fs::create_dir_all(saves_dir)?;

    match fs::hard_link(&legacy_path, &sha_path) {
        Ok(()) => {
            sync_dir(saves_dir);
            if let Err(err) = fs::remove_file(&legacy_path) {
                if err.kind() != io::ErrorKind::NotFound {
                    return Err(err);
                }
            }
            sync_dir(saves_dir);
            Ok(SavePathOutcome::Migrated {
                from: legacy_path,
                to: sha_path,
            })
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            Ok(SavePathOutcome::Existing(sha_path))
        }
        Err(_) => {
            // Filesystem without hard links (e.g. FAT32): copy to unique temp,
            // fsync, and install with kernel-enforced no-clobber semantics.
            let bytes = fs::read(&legacy_path)?;
            static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
            let serial = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let tmp = saves_dir.join(format!(".{rom_sha256}.{}.{serial}.tmp", std::process::id()));
            let write_res = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .and_then(|mut f| {
                    f.write_all(&bytes)?;
                    f.sync_all()
                });
            if let Err(e) = write_res {
                let _ = fs::remove_file(&tmp);
                return Err(e);
            }
            if !install_file_no_clobber(&tmp, &sha_path)? {
                return Ok(SavePathOutcome::Existing(sha_path));
            }
            sync_dir(saves_dir);
            if let Err(err) = fs::remove_file(&legacy_path) {
                if err.kind() != io::ErrorKind::NotFound {
                    return Err(err);
                }
            }
            sync_dir(saves_dir);
            Ok(SavePathOutcome::Migrated {
                from: legacy_path,
                to: sha_path,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller_pak::tests::{once_released, open_released};
    use crate::controller_pak::{open_for_session, PortOnePak};

    /// Leaving would throw the progress away, so the player is kept once.
    #[test]
    fn a_save_that_is_only_in_memory_keeps_the_player_once_it_holds_something() {
        use fn64_runtime::SaveStorage as _;
        let board = SaveStateBoard::default();
        let mut watch = CartridgeWatch::default();
        let unread = &Read::default();
        assert!(watch.before_quit(Ok(()), &board, unread), "a save with a file");
        let (mut save, used) = VolatileSave::new(fn64_runtime::SaveType::Eeprom4k);
        watch.is_volatile(used, &board);
        assert!(watch.before_quit(Ok(()), &board, unread), "nothing to lose");
        save.write_from(8, &[1; 8]);
        let mut held = [0; 8];
        save.read_into(8, &mut held);
        assert_eq!(held, [1; 8]);
        let warning = || board.snapshot().warnings[&Warning::CartridgeNotSaving].clone();
        let before = warning();
        let at_start = Read::all_of(&board);
        assert!(!watch.before_quit(Ok(()), &board, &at_start));
        assert_ne!(warning(), before, "the player reads why the game goes on");
        for part in ["your saves are only in memory", "Leave again to quit without them"] {
            assert!(warning().contains(part), "{}", warning());
        }
        assert!(!watch.before_quit(Ok(()), &board, unread), "not on screen yet");
        let read = Read::all_of(&board);
        assert!(watch.before_quit(Ok(()), &board, &read), "the player chose");
    }

    #[test]
    fn a_cartridge_save_that_cannot_be_flushed_keeps_the_player_once() {
        let refused = || Err(io::Error::other("disk full"));
        let board = SaveStateBoard::default();
        let mut watch = CartridgeWatch::default();
        let unread = &Read::default();
        assert!(!watch.before_quit(refused(), &board, unread));
        assert!(!watch.before_quit(refused(), &board, unread), "not read");
        let read = Read::all_of(&board);
        assert!(watch.before_quit(refused(), &board, &read));
        assert!(watch.before_quit(Ok(()), &board, unread));
        assert!(!board.has_warning(Warning::CartridgeNotSaving));
        assert!(!watch.before_quit(refused(), &board, unread), "new trouble");
    }

    #[test]
    fn the_player_hears_when_the_save_file_falls_behind_and_catches_up() {
        let board = SaveStateBoard::default();
        let mut watch = CartridgeWatch::default();
        watch.note(&board);
        let behind = Rc::new(Cell::new(false));
        watch.has_file(behind.clone());
        watch.note(&board);
        assert!(!board.has_warning(Warning::CartridgeNotSaving));
        behind.set(true);
        watch.note(&board);
        assert!(board.has_warning(Warning::CartridgeNotSaving));

        // The answer to a player who leaves stays up for them to read.
        let refused = || Err(io::Error::other("disk full"));
        assert!(!watch.before_quit(refused(), &board, &Read::default()));
        watch.note(&board);
        let read = Read::all_of(&board);
        assert!(watch.before_quit(refused(), &board, &read));

        assert!(board.take_notice().is_none());
        behind.set(false);
        watch.note(&board);
        assert!(!board.has_warning(Warning::CartridgeNotSaving));
        assert!(board.take_notice().unwrap().text.contains("again"));

        // The page that is settled as the game ends can be the first to fail.
        behind.set(true);
        assert!(!watch.before_quit(refused(), &board, &Read::default()));
        watch.note(&board);
        let read = Read::all_of(&board);
        assert!(watch.before_quit(refused(), &board, &read));
    }

    const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[test]
    fn controller_pak_round_trips_across_profiles_and_releases_writer() {
        let _alone = crate::TEST_FORKS
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        use fn64_runtime::pfs::{ControllerPakBankCount, PFS_BANK_CAPACITY, PFS_BLOCK_SIZE};

        let tmp = tempfile::tempdir().unwrap();
        let profile_a = crate::profile_paths::ProfilePaths::resolve(Some(&tmp.path().join("a")));
        let profile_b = crate::profile_paths::ProfilePaths::resolve(Some(&tmp.path().join("b")));
        let path_a = profile_a.saves_dir().join(format!("{SHA_A}.p1.mpk"));
        let pak =
            fn64_runtime::ControllerPak::with_bank_count(ControllerPakBankCount::new(2).unwrap());
        fs::create_dir_all(profile_a.saves_dir()).unwrap();
        fs::write(&path_a, pak.raw_image()).unwrap();

        let (file, mut pak) = ControllerPakFile::open(profile_a.saves_dir(), SHA_A).unwrap();
        assert!(ControllerPakFile::open(profile_a.saves_dir(), SHA_A).is_err());
        pak.raw_write_block(PFS_BANK_CAPACITY, &[1; PFS_BLOCK_SIZE])
            .unwrap();
        pak.raw_write_block(PFS_BLOCK_SIZE * 8, &[0xA5; PFS_BLOCK_SIZE])
            .unwrap();
        pak.persist(|image| file.write_image(image)).unwrap();
        drop(file);

        let (_file, mut reloaded) = open_released(profile_a.saves_dir(), SHA_A).unwrap();
        assert_eq!(reloaded.raw_image(), pak.raw_image());
        assert_eq!(reloaded.active_bank(), 0);
        reloaded.check_and_repair().unwrap();
        fs::create_dir_all(profile_b.saves_dir()).unwrap();
        let (_isolated_file, isolated) =
            ControllerPakFile::open(profile_b.saves_dir(), SHA_A).unwrap();
        assert_eq!(isolated.bank_count(), ControllerPakBankCount::STANDARD);
        assert!(!profile_b
            .saves_dir()
            .join(format!("{SHA_A}.p1.mpk"))
            .exists());
        assert!(!profile_a.saves_dir().join(format!("{SHA_A}.sav")).exists());
        assert!(fs::read_dir(profile_a.saves_dir()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")
        }));
    }

    #[test]
    fn controller_pak_flush_reads_retained_slot_after_disconnect() {
        let tmp = tempfile::tempdir().unwrap();
        let (file, mut pak) = ControllerPakFile::open(tmp.path(), SHA_A).unwrap();
        assert_eq!(
            file.flush_port_one().unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        let offset = fn64_runtime::pfs::PFS_BLOCK_SIZE * 8;
        let data = [0xD3; fn64_runtime::pfs::PFS_BLOCK_SIZE];
        pak.raw_write_block(offset, &data).unwrap();
        fn64_abi::attach_controller_pak(0, pak);
        fn64_abi::set_controller_port_state(0, fn64_runtime::PortState::Absent);
        file.flush_port_one().unwrap();
        let image = fs::read(file.path()).unwrap();
        assert_eq!(image[offset..offset + data.len()], data);
    }

    #[test]
    fn controller_pak_rejects_invalid_capacity_without_replacing_image() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(format!("{SHA_A}.p1.mpk"));
        fs::write(&path, b"wrong size").unwrap();
        let Err(error) = ControllerPakFile::open(tmp.path(), SHA_A) else {
            panic!("accepted a truncated Controller Pak");
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(path).unwrap(), b"wrong size");
    }

    #[test]
    fn saves_live_under_fn64_saves_in_the_platform_data_dir() {
        assert_eq!(
            saves_dir(Some(PathBuf::from("/home/p/.local/share"))),
            Path::new("/home/p/.local/share/fn64/saves")
        );
        assert_eq!(saves_dir(None), Path::new(".fn64/saves"));
    }

    #[test]
    fn sha_keyed_save_ignores_rom_filename_and_separates_distinct_roms() {
        let dir = Path::new("/data/fn64/saves");
        assert_eq!(
            save_path_for_sha(dir, SHA_A),
            Path::new(&format!("/data/fn64/saves/{SHA_A}.sav"))
        );
        assert_ne!(save_path_for_sha(dir, SHA_A), save_path_for_sha(dir, SHA_B));
    }

    #[test]
    #[should_panic(expected = "invalid ROM SHA-256")]
    fn invalid_sha_digest_traps_loudly() {
        let _ = save_path_for_sha(Path::new("/s"), "../escape");
    }

    fn synthetic_sram(tag: u8) -> Vec<u8> {
        vec![tag; LEGACY_SRAM_BYTES as usize]
    }

    #[test]
    fn legacy_stem_save_migrates_once_and_never_clobbers_existing_sha_save() {
        let tmp = tempfile::tempdir().unwrap();
        let saves = tmp.path();
        let rom_path = Path::new("/roms/synthetic.z64");
        let legacy = legacy_save_path_for_rom(saves, rom_path);
        let original = synthetic_sram(0x42);
        fs::write(&legacy, &original).unwrap();

        let first =
            prepare_save_path(saves, SHA_A, Some(rom_path), CartridgeSaveChip::SramBanked).unwrap();
        let expected_sha = save_path_for_sha(saves, SHA_A);
        assert_eq!(
            first,
            SavePathOutcome::Migrated {
                from: legacy.clone(),
                to: expected_sha.clone(),
            }
        );
        assert_eq!(fs::read(&expected_sha).unwrap(), original);
        assert!(
            !legacy.exists(),
            "legacy file must be moved once, not left behind"
        );

        // Second boot sees Existing and never re-migrates even if another legacy file appears.
        fs::write(&legacy, synthetic_sram(0x99)).unwrap();
        let second =
            prepare_save_path(saves, SHA_A, Some(rom_path), CartridgeSaveChip::SramBanked).unwrap();
        assert_eq!(second, SavePathOutcome::Existing(expected_sha.clone()));
        assert_eq!(
            fs::read(&expected_sha).unwrap(),
            original,
            "existing SHA save must never be overwritten by a legacy file"
        );
    }

    #[test]
    fn migration_skips_non_sram_chip_and_wrong_size_legacy_files() {
        let tmp = tempfile::tempdir().unwrap();
        let saves = tmp.path();
        let rom_path = Path::new("/roms/eeprom_game.z64");
        let legacy = legacy_save_path_for_rom(saves, rom_path);
        fs::write(&legacy, synthetic_sram(0x55)).unwrap();

        // Non-SRAM title must NOT migrate a 32 KiB legacy SRAM file into an EEPROM slot.
        let outcome =
            prepare_save_path(saves, SHA_A, Some(rom_path), CartridgeSaveChip::Eeprom4k).unwrap();
        assert_eq!(
            outcome,
            SavePathOutcome::Fresh(save_path_for_sha(saves, SHA_A))
        );
        assert!(legacy.exists(), "skipped legacy save must remain untouched");

        // Wrong-size legacy file must also be skipped cleanly.
        let short_rom = Path::new("/roms/short.z64");
        let short_legacy = legacy_save_path_for_rom(saves, short_rom);
        fs::write(&short_legacy, b"too-short").unwrap();
        let short_outcome =
            prepare_save_path(saves, SHA_B, Some(short_rom), CartridgeSaveChip::SramBanked)
                .unwrap();
        assert_eq!(
            short_outcome,
            SavePathOutcome::Fresh(save_path_for_sha(saves, SHA_B))
        );
        assert!(short_legacy.exists());
    }

    #[test]
    fn install_file_no_clobber_refuses_to_overwrite_existing_destination() {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("target.sav");
        let src1 = tmp.path().join(".tmp1");
        let src2 = tmp.path().join(".tmp2");
        fs::write(&src1, b"winner").unwrap();
        fs::write(&src2, b"loser").unwrap();

        assert!(install_file_no_clobber(&src1, &dst).unwrap());
        assert_eq!(fs::read(&dst).unwrap(), b"winner");
        assert!(!src1.exists());

        assert!(!install_file_no_clobber(&src2, &dst).unwrap());
        assert_eq!(fs::read(&dst).unwrap(), b"winner");
        assert!(!src2.exists(), "rejected temp file must be cleaned up");
    }

    #[test]
    fn fresh_save_reports_fresh_when_no_legacy_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let outcome = prepare_save_path(
            tmp.path(),
            SHA_B,
            Some(Path::new("/roms/newgame.z64")),
            CartridgeSaveChip::SramBanked,
        )
        .unwrap();
        assert_eq!(
            outcome,
            SavePathOutcome::Fresh(save_path_for_sha(tmp.path(), SHA_B))
        );
    }

    #[test]
    fn legacy_stem_derivation_preserves_old_compatibility_rules() {
        let dir = Path::new("/s");
        assert_eq!(
            legacy_save_path_for_rom(dir, Path::new("/roms/synthetic.v1.2.z64")),
            Path::new("/s/synthetic.v1.2.sav")
        );
        assert_eq!(
            legacy_save_path_for_rom(dir, Path::new("/")),
            Path::new("/s/rom.sav")
        );
    }

    fn crash() -> fn64_abi::GuestCrashReport {
        fn64_abi::GuestCrashReport {
            export: "osEepromWrite_recomp",
            message: "torn write".to_owned(),
            location: None,
            backtrace: None,
            guest_thread: Some(4),
            device_time: None,
            vi_field: None,
        }
    }

    #[test]
    fn a_crashed_guest_leaves_save_storage_unwritten() {
        let outcome = flush_save_storage_at_exit(Some(crash()), || {
            panic!("save storage must not be written after a guest crash")
        });
        assert_eq!(
            outcome.as_deref(),
            Some(
                "not written because the guest crashed: guest crash in osEepromWrite_recomp: \
                 torn write (guest thread 4)"
            )
        );
    }

    #[test]
    fn a_running_guest_flushes_and_reports_each_failure() {
        assert_eq!(flush_save_storage_at_exit(None, || (Ok(()), Ok(()))), None);
        assert_eq!(
            flush_save_storage_at_exit(None, || (Err("disk full".into()), Err("gone".into())))
                .as_deref(),
            Some("cartridge: disk full, Controller Pak: gone")
        );
    }

    #[test]
    fn a_controller_pak_in_use_is_reported_apart_from_a_bad_one() {
        let saves = tempfile::tempdir().expect("temp dir");
        let open = |rom: &str, is_match| open_for_session(saves.path(), rom, is_match);
        let (one, two) = ("1".repeat(64), "2".repeat(64));
        let first = open(&one, false).expect("open");
        assert!(matches!(first, PortOnePak::Mounted(..)));
        let Ok(PortOnePak::PlayWithout { warning, .. }) = open(&one, false) else {
            panic!("the game starts without the pak");
        };
        assert!(warning.contains("another copy of fn64"), "{warning}");
        let refusal = open(&one, true).err().expect("a match needs the pak");
        assert!(refusal.contains("another copy of fn64"), "{refusal}");
        drop(first);
        let closed = |rom: &str, is_match| {
            once_released(
                || open(rom, is_match),
                |opened| match opened {
                    Ok(PortOnePak::Mounted(..)) => false,
                    Ok(PortOnePak::PlayWithout { warning, .. }) => {
                        warning.contains("another copy of fn64")
                    }
                    Err(text) => text.contains("another copy of fn64"),
                },
            )
        };
        assert!(matches!(closed(&one, true), Ok(PortOnePak::Mounted(..))));

        let path = saves.path().join(format!("{two}.p1.mpk"));
        for len in [0, 32_767] {
            fs::write(&path, vec![0; len]).expect("write");
            let refusal = closed(&two, true).err().expect("a match needs the pak");
            let Ok(PortOnePak::PlayWithout { warning, detail }) = closed(&two, false) else {
                panic!("the game starts without the pak");
            };
            assert!(warning.contains("empty or damaged"), "{warning}");
            for text in [detail, refusal] {
                assert!(text.contains(path.to_str().unwrap()), "{text}");
                assert!(text.contains(&format!("invalid {len}-byte")), "{text}");
            }
            assert_eq!(fs::read(&path).expect("read"), vec![0; len]);
        }

        let mut permissions = fs::metadata(&path).expect("metadata").permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&path, permissions).expect("read-only");
        let Ok(PortOnePak::PlayWithout { warning, detail }) = closed(&two, false) else {
            panic!("the game starts without the pak");
        };
        assert!(warning.contains("isn't allowed to change"), "{warning}");
        assert!(detail.contains("this file is read-only"), "{detail}");

        let missing = saves.path().join("unplugged/saves");
        let Ok(PortOnePak::PlayWithout { warning, .. }) = open_for_session(&missing, &two, false)
        else {
            panic!("the game starts without the pak");
        };
        assert!(warning.contains("can't find your saves folder"), "{warning}");
        assert!(open_for_session(&missing, &two, true).is_err());
        assert!(!saves.path().join("unplugged").exists());
    }
}
