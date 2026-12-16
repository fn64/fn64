//! `--save-dir`: the shell's save files through `fn64_boot_harness::save_file`, with each
//! cartridge device access counted and both files checked for saved data.

use std::fs;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;

/// Device reads and writes that reached the backing file during this run, and the chip it was
/// opened for (at boot, or at the guest's first save access when the boot left it provisional).
#[derive(Default)]
pub struct SaveCounts {
    pub reads: AtomicU64,
    pub writes: AtomicU64,
    opened: AtomicU8,
}

const CHIPS: [fn64_runtime::SaveType; 5] = [
    fn64_runtime::SaveType::Eeprom4k,
    fn64_runtime::SaveType::Eeprom16k,
    fn64_runtime::SaveType::SramBanked,
    fn64_runtime::SaveType::FlashRam,
    fn64_runtime::SaveType::ControllerPak,
];

impl SaveCounts {
    fn note_opened(&self, ty: fn64_runtime::SaveType) {
        let code = CHIPS.iter().position(|&c| c == ty).expect("every save type is listed") + 1;
        self.opened.store(code as u8, Ordering::Relaxed);
    }

    pub fn opened(&self) -> Option<fn64_runtime::SaveType> {
        let code = self.opened.load(Ordering::Relaxed) as usize;
        code.checked_sub(1).map(|i| CHIPS[i])
    }
}

/// The shell's write-through cartridge store (`fn64_runtime::FileSaveStorage`), counted.
pub struct CountedFile {
    inner: fn64_runtime::FileSaveStorage,
    counts: Arc<SaveCounts>,
}

impl fn64_runtime::SaveStorage for CountedFile {
    fn len(&self) -> usize {
        self.inner.len()
    }

    fn read_into(&mut self, offset: usize, buf: &mut [u8]) {
        self.counts.reads.fetch_add(1, Ordering::Relaxed);
        self.inner.read_into(offset, buf);
    }

    fn write_from(&mut self, offset: usize, data: &[u8]) {
        self.counts.writes.fetch_add(1, Ordering::Relaxed);
        self.inner.write_from(offset, data);
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

pub fn open_cart(path: &Path, ty: fn64_runtime::SaveType, counts: Arc<SaveCounts>) -> io::Result<CountedFile> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let inner = fn64_runtime::FileSaveStorage::open_for_device(path, ty)?;
    counts.note_opened(ty);
    Ok(CountedFile { inner, counts })
}

/// Does the cartridge save hold anything but the erased fill (`0xFF`)? A missing file holds nothing.
pub fn cart_written(path: &Path) -> io::Result<bool> {
    match fs::read(path) {
        Ok(bytes) => Ok(bytes.iter().any(|&b| b != 0xFF)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

/// Does the Controller Pak image differ from a freshly formatted pak? A missing file does not.
pub fn pak_written(path: &Path) -> io::Result<bool> {
    match fs::read(path) {
        Ok(bytes) => Ok(bytes[..] != *fn64_runtime::ControllerPak::new().raw_image()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_boot_harness::save_file::{save_path_for_sha, write_atomic, ControllerPakFile};
    use fn64_runtime::SaveStorage as _;
    use std::path::PathBuf;

    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fn64-stage-d-saves-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_cartridge_save_written_in_one_run_reloads_in_the_next() {
        let dir = scratch("cart");
        let path = save_path_for_sha(&dir, SHA);
        assert!(!cart_written(&path).unwrap(), "no file yet");
        let counts = Arc::new(SaveCounts::default());
        assert_eq!(counts.opened(), None);
        let mut first = open_cart(&path, fn64_runtime::SaveType::Eeprom4k, counts.clone()).unwrap();
        assert_eq!(first.len(), 512);
        assert_eq!(counts.opened(), Some(fn64_runtime::SaveType::Eeprom4k));
        assert!(!cart_written(&path).unwrap(), "a fresh store is the erased fill");
        first.write_from(8, &[1, 2, 3]);
        drop(first);
        assert!(cart_written(&path).unwrap(), "written through before any flush");
        assert_eq!(counts.writes.load(Ordering::Relaxed), 1);

        let again = Arc::new(SaveCounts::default());
        let mut second = open_cart(&path, fn64_runtime::SaveType::Eeprom4k, again.clone()).unwrap();
        let mut buf = [0u8; 4];
        second.read_into(7, &mut buf);
        assert_eq!(buf, [0xFF, 1, 2, 3]);
        assert_eq!(again.reads.load(Ordering::Relaxed), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_save_of_another_device_size_is_refused() {
        let dir = scratch("size");
        let path = save_path_for_sha(&dir, SHA);
        drop(open_cart(&path, fn64_runtime::SaveType::SramBanked, Arc::default()).unwrap());
        let Err(err) = open_cart(&path, fn64_runtime::SaveType::Eeprom4k, Arc::default()) else {
            panic!("a 32 KiB save opened as 512 B EEPROM");
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_unused_controller_pak_is_no_save_and_a_written_block_is() {
        let dir = scratch("pak");
        let (file, mut pak) = ControllerPakFile::open(&dir, SHA).unwrap();
        assert!(!pak_written(file.path()).unwrap(), "no image yet");
        pak.persist(|image| write_atomic(file.path(), image)).unwrap();
        assert!(!pak_written(file.path()).unwrap(), "a formatted, unused pak");
        pak.raw_write_block(0x40, &[0x5A; 32]).unwrap();
        pak.persist(|image| write_atomic(file.path(), image)).unwrap();
        assert!(pak_written(file.path()).unwrap());
        drop(file);
        let (_file, reloaded) = ControllerPakFile::open(&dir, SHA).unwrap();
        assert_eq!(reloaded.raw_image(), pak.raw_image());
        fs::remove_dir_all(&dir).unwrap();
    }
}
