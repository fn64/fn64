//! One writer per cartridge save: a game that has a `.sav` file holds its lock
//! from before the save is read or created until the process ends.
//!
//! The lock file is beside the save itself, after every link has been followed.
//! So two profiles whose save folders or files lead to one save share its lock,
//! which one beside a profile's own locks would miss.

use std::ffi::OsString;
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::cartridge_file::destination;
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
use crate::cartridge_file::{follow, open_confined_saves_dir};
#[cfg(any(fn64_game_linked, test))]
use crate::save_file::{
    legacy_save_to_migrate, prepare_save_path, save_path_for_sha, SavePathOutcome,
};
#[cfg(any(fn64_game_linked, test))]
use fn64_boot_harness::CartridgeSaveChip;

pub const IN_USE: &str = "This game is already open in another window.";

/// How long to wait for another holder: a window that is just closing, or on
/// Windows the process that this one replaces, which ends after this one starts.
const PATIENCE: Duration = Duration::from_secs(3);

#[derive(Debug, thiserror::Error)]
pub enum SaveLockError {
    #[error("{IN_USE}")]
    InUse,
    #[error("cannot lock the save file: {0}")]
    Io(#[from] io::Error),
}

/// The right to write one cartridge save.
///
/// The operating system owns the lock and releases it when the process ends in
/// any way. The lock file itself means nothing and is never deleted: a process
/// could be about to lock it.
#[derive(Debug)]
pub struct SaveLock {
    save: PathBuf,
    /// Every file that others must not write now, with its lock.
    held: Vec<(PathBuf, File)>,
}

impl SaveLock {
    /// For the save at `path`, which may be a link and need not exist.
    pub fn acquire(path: &Path) -> Result<Self, SaveLockError> {
        Self::acquire_within(path, PATIENCE)
    }

    /// For an isolated mod-profile save at `path`, which MUST remain strictly
    /// inside `confined_root` with zero symlinks on any component, save file,
    /// or `.lock` file, and without creating missing folders.
    #[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
    pub fn acquire_confined(confined_root: &Path, path: &Path) -> Result<Self, SaveLockError> {
        let mut lock = Self {
            save: PathBuf::new(),
            held: Vec::new(),
        };
        lock.hold_confined(confined_root, path, PATIENCE)?;
        Ok(lock)
    }

    /// For the save of a linked game, which this migrates once from
    /// `<stem>.sav`: see [`prepare_save_path`]. That file can be a link, so the
    /// save it leads to is locked too before anything moves.
    #[cfg(any(fn64_game_linked, test))]
    pub fn acquire_and_migrate(
        saves_dir: &Path,
        rom_sha256: &str,
        rom_path: &Path,
        save_chip: CartridgeSaveChip,
    ) -> Result<Self, SaveLockError> {
        let path = save_path_for_sha(saves_dir, rom_sha256);
        let mut lock = Self::acquire(&path)?;
        let rom_path = Some(rom_path);
        let migrated = match legacy_save_to_migrate(saves_dir, rom_sha256, rom_path, save_chip) {
            Ok(None) => return Ok(lock),
            Ok(Some(legacy)) => {
                lock.hold(|| destination(&legacy), PATIENCE)?;
                prepare_save_path(saves_dir, rom_sha256, rom_path, save_chip)
            }
            Err(error) => Err(error),
        };
        match migrated {
            Ok(SavePathOutcome::Migrated { from, to }) => println!(
                "[fn64-shell] migrated legacy save {} -> {}",
                from.display(),
                to.display()
            ),
            Ok(_) => {}
            Err(error) => eprintln!(
                "[fn64-shell] WARNING: save migration check for {rom_sha256} failed ({error}) -- \
                 attempting direct open"
            ),
        }
        lock.hold(|| destination(&path), PATIENCE)?;
        Ok(lock)
    }

    /// Where the save really is.
    pub fn save(&self) -> &Path {
        &self.save
    }

    fn acquire_within(path: &Path, patience: Duration) -> Result<Self, SaveLockError> {
        let mut lock = Self {
            save: PathBuf::new(),
            held: Vec::new(),
        };
        lock.hold(|| destination(path), patience)?;
        Ok(lock)
    }

    /// Lock the save that `find` leads to, and make it the one this is for.
    ///
    /// Interleaving: between `find` and the lock, or during the wait for it, the
    /// holder migrates a link to the place this process has found, and exits.
    /// The save is then where that link leads. So only a place that `find` still
    /// gives while its lock is held counts.
    fn hold(
        &mut self,
        mut find: impl FnMut() -> io::Result<PathBuf>,
        patience: Duration,
    ) -> Result<(), SaveLockError> {
        let deadline = Instant::now() + patience;
        loop {
            let save = find()?;
            if self.held.iter().any(|(held, _)| *held == save) {
                self.save = save;
                return Ok(());
            }
            let file = lock_by(&save, deadline)?;
            self.held.push((save, file));
        }
    }

    #[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
    fn hold_confined(
        &mut self,
        confined_root: &Path,
        path: &Path,
        patience: Duration,
    ) -> Result<(), SaveLockError> {
        let deadline = Instant::now() + patience;
        let (saves_dir, save_name, save) = open_confined_saves_dir(confined_root, path)?;
        let lock_name = format!("{save_name}.lock");
        let file = saves_dir.open_or_create_lock(&lock_name)?;
        wait_for_lock(&file, deadline)?;
        // Re-verify confinement through a fresh pinned walk while holding the lock.
        let (_, _, verified) = open_confined_saves_dir(confined_root, path)?;
        if verified != save {
            return Err(SaveLockError::Io(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "confined save path changed while acquiring lock",
            )));
        }
        self.save = save.clone();
        self.held.push((save, file));
        Ok(())
    }
}

fn lock_by(save: &Path, deadline: Instant) -> Result<File, SaveLockError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_file(save))?;
    wait_for_lock(&file, deadline)?;
    Ok(file)
}

fn wait_for_lock(file: &File, deadline: Instant) -> Result<(), SaveLockError> {
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(TryLockError::Error(error)) => return Err(error.into()),
            Err(TryLockError::WouldBlock) if Instant::now() >= deadline => {
                return Err(SaveLockError::InUse)
            }
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// Whether a game has the save at `path` now. Only to tell the player before a
/// window closes for it: the game that starts takes the lock itself.
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
pub fn in_use(path: &Path) -> bool {
    let lock = follow(path).and_then(|save| File::open(lock_file(&save)));
    // Shared, so that two windows that ask at once do not find each other.
    lock.is_ok_and(|lock| matches!(lock.try_lock_shared(), Err(TryLockError::WouldBlock)))
}

fn lock_file(save: &Path) -> PathBuf {
    let mut name = OsString::from(save);
    name.push(".lock");
    name.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cartridge_file::CartridgeFile;
    use crate::controller_pak::tests::once_released;
    use fn64_runtime::{FileSaveStorage, SaveStorage as _, SaveType};

    /// A child that another test forks holds a dropped lock until its exec.
    fn acquire(path: &Path) -> SaveLock {
        let lock = || SaveLock::acquire_within(path, Duration::ZERO);
        once_released(lock, |lock| matches!(lock, Err(SaveLockError::InUse))).unwrap()
    }

    fn refused(path: &Path) -> bool {
        let lock = SaveLock::acquire_within(path, Duration::ZERO);
        matches!(lock, Err(SaveLockError::InUse))
    }

    #[test]
    fn one_holder_per_save_which_the_lock_never_touches() {
        let root = tempfile::tempdir().unwrap();
        let [one, two] = ["one.sav", "two.sav"].map(|name| root.path().join("saves").join(name));
        assert!(!in_use(&one));
        assert!(!root.path().join("saves").exists(), "asking makes nothing");
        let held = SaveLock::acquire(&one).unwrap();
        assert!(!one.exists(), "locked before it is created");
        std::fs::write(&one, "a save").unwrap();
        assert!(refused(&one) && in_use(&one));
        assert!(!in_use(&two), "it has never been locked");
        drop(acquire(&two));
        drop(held);
        assert_eq!(acquire(&one).save(), std::fs::canonicalize(&one).unwrap());
        assert_eq!(std::fs::read(&one).unwrap(), b"a save");
        assert!(!once_released(|| in_use(&one), |in_use| *in_use));
    }

    #[cfg(unix)]
    #[test]
    fn every_path_to_a_save_has_the_same_lock() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let [real, folder, files] = ["real", "folder", "files"].map(|name| root.path().join(name));
        for folder in [&real, &files] {
            std::fs::create_dir(folder).unwrap();
        }
        symlink("real", &folder).unwrap();
        symlink("../folder/a.sav", files.join("b.sav")).unwrap();
        for exists in [false, true] {
            if exists {
                std::fs::write(real.join("a.sav"), "").unwrap();
            }
            let paths = [
                real.join("a.sav"),
                folder.join("a.sav"),
                files.join("b.sav"),
            ];
            for held in &paths {
                let _lock = acquire(held);
                for path in &paths {
                    assert!(refused(path) && in_use(path), "{held:?}, {path:?}");
                }
            }
        }
        let made = std::fs::read_dir(files).unwrap().count();
        assert_eq!(made, 1, "only the link");
    }

    #[cfg(unix)]
    #[test]
    fn a_save_that_moved_before_its_lock_came_is_locked_where_it_is_now() {
        let root = tempfile::tempdir().unwrap();
        let [save, real] = ["a.sav", "real.sav"].map(|name| root.path().join(name));
        let mut lock = acquire(&root.path().join("another.sav"));
        let mut migrated = false;
        let find = || {
            let found = destination(&save);
            if !std::mem::replace(&mut migrated, true) {
                std::fs::write(&real, "a save")?;
                std::os::unix::fs::symlink("real.sav", &save)?;
            }
            found
        };
        lock.hold(find, Duration::ZERO).unwrap();
        assert_eq!(lock.save(), std::fs::canonicalize(&real).unwrap());
        assert!(refused(&real) && refused(&save) && in_use(&save));
    }

    const FOLDER: &str = "SAVE_LOCK_TEST_FOLDER";
    const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const CHIP: CartridgeSaveChip = CartridgeSaveChip::SramBanked;

    /// What a linked game does with its save at the start.
    fn start_linked_game(saves: &Path) -> Result<(SaveLock, CartridgeFile), SaveLockError> {
        let lock = SaveLock::acquire_and_migrate(saves, SHA, Path::new("old.z64"), CHIP)?;
        if lock.save().exists() {
            FileSaveStorage::open_for_device(lock.save(), SaveType::SramBanked)?;
        }
        let file = CartridgeFile::open(lock.save(), SaveType::SramBanked)?;
        Ok((lock, file))
    }

    #[test]
    #[ignore = "the second process of the test below"]
    fn another_window() {
        let Some(saves) = std::env::var_os(FOLDER) else {
            return;
        };
        match start_linked_game(Path::new(&saves)) {
            Ok((_lock, mut file)) => {
                file.write_from(8, &[9; 8]);
                file.flush().unwrap();
                println!("PLAYED");
            }
            Err(error) => println!("{error}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_second_window_cannot_play_a_save_whose_legacy_link_the_first_one_migrated() {
        let root = tempfile::tempdir().unwrap();
        let [saves, other] = ["saves", "other"].map(|name| root.path().join(name));
        for folder in [&saves, &other] {
            std::fs::create_dir(folder).unwrap();
        }
        let real = saves.join("real.sav");
        std::fs::write(&real, [0; 32 * 1024]).unwrap();
        for legacy in [&saves, &other].map(|folder| folder.join("old.sav")) {
            std::os::unix::fs::symlink(&real, legacy).unwrap();
        }
        let play = |saves: &Path| {
            let _forks = crate::hold_test_forks();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "save_lock::tests::another_window"])
                .args(["--ignored", "--nocapture"])
                .env(FOLDER, saves)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        let (lock, mut file) = start_linked_game(&saves).unwrap();
        let sha_path = save_path_for_sha(&saves, SHA);
        assert!(sha_path.is_symlink(), "migrated");
        file.write_from(8, &[1; 8]);
        // The same profile, and another one that has yet to migrate its link.
        for folder in [&saves, &other] {
            let said = play(folder);
            assert!(said.contains(IN_USE) && !said.contains("PLAYED"), "{said}");
        }
        assert!(
            other.join("old.sav").is_symlink(),
            "a refused start moves nothing"
        );
        assert!(in_use(&sha_path));
        assert_eq!(std::fs::read(&real).unwrap()[8..16], [1; 8]);
        assert_eq!(lock.save(), std::fs::canonicalize(&real).unwrap());

        drop((lock, file));
        let said = play(&saves);
        assert!(said.contains("PLAYED"), "{said}");
        assert_eq!(std::fs::read(&real).unwrap()[8..16], [9; 8]);
    }

    /// Another profile plays the legacy file itself, through a link.
    #[cfg(unix)]
    #[test]
    fn a_legacy_save_that_is_in_use_is_not_migrated() {
        let root = tempfile::tempdir().unwrap();
        let legacy = root.path().join("old.sav");
        std::fs::write(&legacy, [0; 32 * 1024]).unwrap();
        let held = acquire(&legacy);
        let refused = start_linked_game(root.path());
        assert!(matches!(refused, Err(SaveLockError::InUse)));
        assert!(legacy.exists());
        drop(held);
        let start = || start_linked_game(root.path());
        let (lock, _) =
            once_released(start, |lock| matches!(lock, Err(SaveLockError::InUse))).unwrap();
        let moved = save_path_for_sha(root.path(), SHA);
        assert_eq!(lock.save(), std::fs::canonicalize(moved).unwrap());
        assert!(!legacy.exists());
    }

    #[test]
    fn a_wait_covers_a_holder_that_is_about_to_exit() {
        let root = tempfile::tempdir().unwrap();
        let save = root.path().join("a.sav");
        let held = SaveLock::acquire(&save).unwrap();
        let exiting = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(held);
        });
        SaveLock::acquire(&save).unwrap();
        exiting.join().unwrap();
    }

    #[test]
    fn a_save_that_cannot_be_locked_is_not_in_use() {
        let root = tempfile::tempdir().unwrap();
        let save = root.path().join("a.sav");
        std::fs::create_dir(lock_file(&save)).unwrap();
        assert!(matches!(
            SaveLock::acquire(&save),
            Err(SaveLockError::Io(_))
        ));
        assert!(!in_use(&save));
    }

    #[cfg(fn64_runtime_rom)]
    mod per_game_profile_tests {
        use super::*;
        use crate::controller_pak::{open_for_session, ControllerPakFile, PortOnePak};
        use crate::profile_paths::ProfilePaths;
        use crate::save_file::save_path_for_sha;
        use crate::save_states::locked_out;
        use fn64_session::save_states::{StateSlot, StatesLock, StatesLockError};
        use std::io::{BufRead as _, BufReader, Read as _};
        use std::process::{Command, Stdio};

        const ROM_A_BYTES: [u8; 32] = [0xAA; 32];
        const ROM_B_BYTES: [u8; 32] = [0xBB; 32];
        const ROM_A_HEX: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        const ROM_B_HEX: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        #[test]
        fn two_instances_same_game_cannot_overwrite_save_and_report_clear_explanation() {
            for save_type in [
                SaveType::Eeprom4k,
                SaveType::Eeprom16k,
                SaveType::SramBanked,
                SaveType::FlashRam,
            ] {
                let root = tempfile::tempdir().unwrap();
                let profile = ProfilePaths::resolve(Some(root.path()));
                std::fs::create_dir_all(profile.saves_dir()).unwrap();

                let save_path = save_path_for_sha(profile.saves_dir(), ROM_A_HEX);
                let lock_a = acquire(&save_path);
                let mut cart_a = CartridgeFile::open(lock_a.save(), save_type).unwrap();
                cart_a.write_from(0, b"FIRST123");
                cart_a.flush().unwrap();

                let (pak_a, mut pak_mem) =
                    ControllerPakFile::open(profile.saves_dir(), ROM_A_HEX).unwrap();
                let mut pak_img = pak_mem.raw_image().to_vec();
                pak_img[0x4000] = 0x5A;
                pak_a.write_image(&pak_img).unwrap();
                pak_mem = fn64_runtime::ControllerPak::from_raw_image(pak_img.into_boxed_slice())
                    .unwrap();
                let _ = pak_mem.active_bank();

                let states_a = StatesLock::acquire(&profile.states_dir(), ROM_A_BYTES).unwrap();

                // Second copy targeting the SAME game on the SAME profile is refused on all three
                // save surfaces with clear user-facing messages and never touches the first copy's data.
                let cart_err = SaveLock::acquire_within(&save_path, Duration::ZERO).unwrap_err();
                assert!(matches!(cart_err, SaveLockError::InUse));
                assert_eq!(cart_err.to_string(), IN_USE);
                assert!(in_use(&save_path));

                let Ok(PortOnePak::PlayWithout { warning, .. }) =
                    open_for_session(profile.saves_dir(), ROM_A_HEX, false)
                else {
                    panic!("second copy of same game must not mount locked Controller Pak");
                };
                assert!(warning.contains("another copy of fn64"), "{warning}");

                let states_err =
                    StatesLock::acquire(&profile.states_dir(), ROM_A_BYTES).unwrap_err();
                assert!(matches!(states_err, StatesLockError::InUse));
                let banner = locked_out(&states_err);
                assert!(
                    banner.contains("Another fn64 window is already running this game")
                        && banner.contains("disabled here to protect your progress"),
                    "{banner}"
                );

                // First copy's on-disk .sav and .p1.mpk remain byte-for-byte intact.
                assert_eq!(&std::fs::read(&save_path).unwrap()[..8], b"FIRST123");
                assert_eq!(std::fs::read(pak_a.path()).unwrap()[0x4000], 0x5A);

                drop((states_a, pak_a, cart_a, lock_a));
            }
        }

        #[test]
        fn two_instances_different_games_on_one_profile_save_in_game_and_states_cleanly() {
            let root = tempfile::tempdir().unwrap();
            let profile = ProfilePaths::resolve(Some(root.path()));
            std::fs::create_dir_all(profile.saves_dir()).unwrap();

            let save_a_path = save_path_for_sha(profile.saves_dir(), ROM_A_HEX);
            let save_b_path = save_path_for_sha(profile.saves_dir(), ROM_B_HEX);

            // Both games open concurrently on the SAME profile.
            let lock_a = acquire(&save_a_path);
            let lock_b = acquire(&save_b_path);
            let mut cart_a = CartridgeFile::open(lock_a.save(), SaveType::SramBanked).unwrap();
            let mut cart_b = CartridgeFile::open(lock_b.save(), SaveType::FlashRam).unwrap();
            let (pak_a, pak_a_mem) =
                ControllerPakFile::open(profile.saves_dir(), ROM_A_HEX).unwrap();
            let (pak_b, pak_b_mem) =
                ControllerPakFile::open(profile.saves_dir(), ROM_B_HEX).unwrap();
            let states_a = StatesLock::acquire(&profile.states_dir(), ROM_A_BYTES).unwrap();
            let states_b = StatesLock::acquire(&profile.states_dir(), ROM_B_BYTES).unwrap();

            // Both write cartridge saves, Controller Paks, and save-state slots while both are live.
            cart_a.write_from(0, b"GAME_A!!");
            cart_a.flush().unwrap();
            cart_b.write_from(0, b"GAME_B!!");
            cart_b.flush().unwrap();

            let mut img_a = pak_a_mem.raw_image().to_vec();
            img_a[0x4000] = 0x11;
            pak_a.write_image(&img_a).unwrap();
            let mut img_b = pak_b_mem.raw_image().to_vec();
            img_b[0x4000] = 0x22;
            pak_b.write_image(&img_b).unwrap();

            let slots_a = states_a.slots();
            let slots_b = states_b.slots();
            slots_a.write(StateSlot::One, b"state-payload-A").unwrap();
            slots_b.write(StateSlot::One, b"state-payload-B").unwrap();

            assert_eq!(&std::fs::read(&save_a_path).unwrap()[..8], b"GAME_A!!");
            assert_eq!(&std::fs::read(&save_b_path).unwrap()[..8], b"GAME_B!!");
            assert_eq!(std::fs::read(pak_a.path()).unwrap()[0x4000], 0x11);
            assert_eq!(std::fs::read(pak_b.path()).unwrap()[0x4000], 0x22);
            assert_eq!(slots_a.read(StateSlot::One).unwrap(), b"state-payload-A");
            assert_eq!(slots_b.read(StateSlot::One).unwrap(), b"state-payload-B");

            drop((states_a, states_b, pak_a, pak_b, cart_a, cart_b, lock_a, lock_b));
        }

        const CRASH_PROFILE: &str = "SAVE_LOCK_CRASH_PROFILE";

        #[test]
        #[ignore = "child process for killed_first_holder_immediately_releases_per_game_os_locks"]
        fn crash_holder_child() {
            let Some(dir) = std::env::var_os(CRASH_PROFILE) else {
                return;
            };
            let profile = ProfilePaths::resolve(Some(Path::new(&dir)));
            let save_path = save_path_for_sha(profile.saves_dir(), ROM_A_HEX);
            let lock = SaveLock::acquire(&save_path).expect("child save lock");
            let mut cart = CartridgeFile::open(lock.save(), SaveType::Eeprom4k).expect("cart");
            cart.write_from(0, b"HOLDER01");
            cart.flush().expect("flush");
            let _pak = ControllerPakFile::open(profile.saves_dir(), ROM_A_HEX).expect("child pak");
            let _states =
                StatesLock::acquire(&profile.states_dir(), ROM_A_BYTES).expect("child states");
            println!("\nLOCKED");
            let _ = std::io::stdin().read(&mut [0]);
            unreachable!("parent kills child to simulate crash");
        }

        #[test]
        fn killed_first_holder_immediately_releases_per_game_os_locks() {
            let root = tempfile::tempdir().unwrap();
            let profile = ProfilePaths::resolve(Some(root.path()));
            std::fs::create_dir_all(profile.saves_dir()).unwrap();

            let mut child = {
                let _forks = crate::hold_test_forks();
                Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "save_lock::tests::per_game_profile_tests::crash_holder_child",
                        "--ignored",
                        "--nocapture",
                    ])
                    .env(CRASH_PROFILE, root.path())
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .expect("spawn crash holder child")
            };

            let stdout = BufReader::new(child.stdout.take().unwrap());
            let locked = stdout.lines().any(|line| line.unwrap() == "LOCKED");
            assert!(locked, "child never signaled LOCKED");

            let save_a = save_path_for_sha(profile.saves_dir(), ROM_A_HEX);
            let save_b = save_path_for_sha(profile.saves_dir(), ROM_B_HEX);

            // While child is alive: ROM A is locked on every surface; ROM B saves cleanly.
            assert!(refused(&save_a));
            assert!(matches!(
                open_for_session(profile.saves_dir(), ROM_A_HEX, false),
                Ok(PortOnePak::PlayWithout { .. })
            ));
            assert!(matches!(
                StatesLock::acquire(&profile.states_dir(), ROM_A_BYTES),
                Err(StatesLockError::InUse)
            ));

            let lock_b = acquire(&save_b);
            let mut cart_b = CartridgeFile::open(lock_b.save(), SaveType::Eeprom4k).unwrap();
            cart_b.write_from(0, b"OTHER_OK");
            cart_b.flush().unwrap();
            let states_b = StatesLock::acquire(&profile.states_dir(), ROM_B_BYTES).unwrap();
            drop((states_b, cart_b, lock_b));

            // Kill child hard (simulated crash): OS kernel releases every lock immediately.
            child.kill().unwrap();
            child.wait().unwrap();

            let lock_a = acquire(&save_a);
            let mut cart_a = CartridgeFile::open(lock_a.save(), SaveType::Eeprom4k).unwrap();
            let mut prev = [0u8; 8];
            cart_a.read_into(0, &mut prev);
            assert_eq!(&prev, b"HOLDER01", "crashed holder's flushed save persists");
            cart_a.write_from(0, b"NEXT_OK!");
            cart_a.flush().unwrap();
            let (_pak_a, _) = ControllerPakFile::open(profile.saves_dir(), ROM_A_HEX).unwrap();
            let states_a = StatesLock::acquire(&profile.states_dir(), ROM_A_BYTES).unwrap();
            states_a.slots().write(StateSlot::One, b"after-crash").unwrap();

            assert_eq!(&std::fs::read(&save_a).unwrap()[..8], b"NEXT_OK!");
            assert_eq!(
                states_a.slots().read(StateSlot::One).unwrap(),
                b"after-crash"
            );
        }
    }
}
