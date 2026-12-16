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
//! separate writer lock survives atomic image replacement.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use fn64_boot_harness::CartridgeSaveChip;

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

/// Canonical SHA-keyed save file path: `<saves_dir>/<sha256>.sav`.
///
/// Panics loudly if `rom_sha256` is not 64 lowercase ASCII hex digits, so a
/// corrupted or unvalidated identifier can never write to an arbitrary path.
pub fn save_path_for_sha(saves_dir: &Path, rom_sha256: &str) -> PathBuf {
    assert!(
        fn64_boot_harness::is_valid_sha256_hex(rom_sha256),
        "save_path_for_sha: invalid ROM SHA-256 {rom_sha256:?} (expected 64 lowercase hex digits)"
    );
    saves_dir.join(format!("{rom_sha256}.sav"))
}

/// A Controller Pak image and its exclusive host writer for one play session.
/// The lock lives beside the image because renaming replaces the image inode.
pub struct ControllerPakFile {
    path: PathBuf,
    _lock: fs::File,
}

impl ControllerPakFile {
    pub fn open(
        saves_dir: &Path,
        rom_sha256: &str,
    ) -> io::Result<(Self, fn64_runtime::ControllerPak)> {
        use fn64_runtime::pfs::{PFS_BANK_CAPACITY, PFS_MAX_BANKS};

        let path = save_path_for_sha(saves_dir, rom_sha256).with_extension("p1.mpk");
        let result = (|| {
            fs::create_dir_all(saves_dir)?;
            let lock = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path.with_extension("mpk.lock"))?;
            lock.try_lock().map_err(io::Error::from)?;

            let pak = match fs::File::open(&path) {
                Ok(file) => {
                    let mut bytes = Vec::new();
                    let max_len = PFS_BANK_CAPACITY * usize::from(PFS_MAX_BANKS);
                    file.take(max_len as u64 + 1).read_to_end(&mut bytes)?;
                    let len = bytes.len();
                    fn64_runtime::ControllerPak::from_raw_image(bytes.into_boxed_slice()).map_err(
                        |_| {
                            io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!("invalid {len}-byte Controller Pak bank image"),
                            )
                        },
                    )?
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    fn64_runtime::ControllerPak::new()
                }
                Err(err) => return Err(err),
            };
            Ok((
                Self {
                    path: path.clone(),
                    _lock: lock,
                },
                pak,
            ))
        })();
        result.map_err(|err| io::Error::new(err.kind(), format!("{}: {err}", path.display())))
    }

    pub fn flush_port_one(&self) -> io::Result<()> {
        fn64_abi::flush_controller_pak(0, |image| self.write_image(image))
    }

    fn write_image(&self, image: &[u8]) -> io::Result<()> {
        write_atomic(&self.path, image)
            .map_err(|err| io::Error::new(err.kind(), format!("{}: {err}", self.path.display())))
    }
}

/// Stage and sync bytes beside the destination before replacing it atomically.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let file_name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "atomic write path has no file name",
        )
    })?;
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let (temp, mut file) = loop {
        let mut temp_name = std::ffi::OsString::from(".");
        temp_name.push(file_name);
        temp_name.push(format!(
            ".{}.{}.tmp",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        let temp = path.with_file_name(temp_name);
        match OpenOptions::new().write(true).create_new(true).open(&temp) {
            Ok(file) => break (temp, file),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    };
    let write = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = write.and_then(|()| fs::rename(&temp, path)) {
        let _ = fs::remove_file(&temp);
        return Err(err);
    }
    sync_dir(parent);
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

/// Fsync a directory after creating, renaming, or unlinking a durable file.
pub(crate) fn sync_dir(dir: &Path) {
    if let Ok(handle) = fs::File::open(dir) {
        let _ = handle.sync_all();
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
    if sha_path.try_exists()? {
        return Ok(SavePathOutcome::Existing(sha_path));
    }
    let Some(rom_path) = legacy_rom_path else {
        return Ok(SavePathOutcome::Fresh(sha_path));
    };
    let legacy_path = legacy_save_path_for_rom(saves_dir, rom_path);
    if legacy_path == sha_path || !legacy_path.is_file() {
        return Ok(SavePathOutcome::Fresh(sha_path));
    }
    if save_chip != CartridgeSaveChip::SramBanked {
        eprintln!(
            "[fn64-shell] WARNING: skipping legacy SRAM save migration from {} because this \
             title declares {save_chip:?} (leaving legacy file untouched)",
            legacy_path.display()
        );
        return Ok(SavePathOutcome::Fresh(sha_path));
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
        return Ok(SavePathOutcome::Fresh(sha_path));
    }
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

/// Persist save storage at exit unless the guest crashed. The crashed export
/// may have stopped mid-write; persisting its save buffers could replace a
/// good save with a torn one. Returns why storage was not (fully) persisted.
pub(crate) fn flush_save_storage_at_exit(
    crash: Option<fn64_abi::GuestCrashReport>,
    flush: impl FnOnce() -> (Result<(), String>, Result<(), String>),
) -> Option<String> {
    if let Some(crash) = crash {
        return Some(format!("not written because the guest crashed: {crash}"));
    }
    match flush() {
        (Ok(()), Ok(())) => None,
        (Err(err), Ok(())) => Some(format!("cartridge: {err}")),
        (Ok(()), Err(err)) => Some(format!("Controller Pak: {err}")),
        (Err(cart), Err(pak)) => Some(format!("cartridge: {cart}, Controller Pak: {pak}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[test]
    fn controller_pak_round_trips_across_profiles_and_releases_writer() {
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

        let (_file, mut reloaded) = ControllerPakFile::open(profile_a.saves_dir(), SHA_A).unwrap();
        assert_eq!(reloaded.raw_image(), pak.raw_image());
        assert_eq!(reloaded.active_bank(), 0);
        reloaded.check_and_repair().unwrap();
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
        file.flush_port_one().unwrap();
        assert!(
            !file.path.exists(),
            "the runtime's default Pak is never written over the player's file"
        );
        let offset = fn64_runtime::pfs::PFS_BLOCK_SIZE * 8;
        let data = [0xD3; fn64_runtime::pfs::PFS_BLOCK_SIZE];
        pak.raw_write_block(offset, &data).unwrap();
        fn64_abi::attach_controller_pak(0, pak);
        fn64_abi::set_controller_port_state(0, fn64_runtime::PortState::Absent);
        file.flush_port_one().unwrap();
        let image = fs::read(&file.path).unwrap();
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
        let rom_path = Path::new("/roms/wm2000.z64");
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
            legacy_save_path_for_rom(dir, Path::new("/roms/wm2000.v1.2.z64")),
            Path::new("/s/wm2000.v1.2.sav")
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
}
