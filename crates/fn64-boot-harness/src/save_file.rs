//! The shell's save files, shared with headless probes: `<saves_dir>/<normalized ROM sha256>.sav`
//! for the cartridge and a raw bank image at `<saves_dir>/<sha256>.p1.mpk` for a port-1
//! Controller Pak, plus the exit flush that never persists after a guest crash. The shell owns
//! the saves directory and the legacy-name migration (`fn64-shell/src/save_file.rs`).

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Canonical SHA-keyed save file path: `<saves_dir>/<sha256>.sav`.
///
/// Panics loudly if `rom_sha256` is not 64 lowercase ASCII hex digits, so a
/// corrupted or unvalidated identifier can never write to an arbitrary path.
pub fn save_path_for_sha(saves_dir: &Path, rom_sha256: &str) -> PathBuf {
    assert!(
        crate::is_valid_sha256_hex(rom_sha256),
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

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn write_image(&self, image: &[u8]) -> io::Result<()> {
        write_atomic(&self.path, image)
            .map_err(|err| io::Error::new(err.kind(), format!("{}: {err}", self.path.display())))
    }
}

/// Stage and sync bytes beside the destination before replacing it atomically.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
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

/// Fsync a directory after creating, renaming, or unlinking a durable file.
pub fn sync_dir(dir: &Path) {
    if let Ok(handle) = fs::File::open(dir) {
        let _ = handle.sync_all();
    }
}

/// Persist save storage at exit unless the guest crashed. The crashed export
/// may have stopped mid-write; persisting its save buffers could replace a
/// good save with a torn one. Returns why storage was not (fully) persisted.
pub fn flush_save_storage_at_exit(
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
