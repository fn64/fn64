//! `--save-dir`: the shell's save files through `fn64_boot_harness::save_file`, with each
//! cartridge device access counted and both files checked for saved data.

use crate::power_on::Held;
use crate::save_manifest::sha256_hex;
use fn64_runtime::SaveStorage as _;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Device reads and writes that reached the backing file during this run.
#[derive(Default)]
pub struct SaveCounts {
    pub reads: AtomicU64,
    pub writes: AtomicU64,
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

/// The store, and what the guest finds in it: a fresh file is created at the device's
/// size; an existing file of another size is refused without modifying it.
/// The read made here to say so is not counted.
pub fn open_cart(path: &Path, ty: fn64_runtime::SaveType, counts: Arc<SaveCounts>) -> io::Result<(CountedFile, Held)> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut inner = fn64_runtime::FileSaveStorage::open_for_device(path, ty)?;
    let mut image = vec![0; inner.len()];
    inner.read_into(0, &mut image);
    Ok((CountedFile { inner, counts }, cart_image_held(&image)))
}

fn held(blank: bool, image: &[u8]) -> Held {
    if blank { Held::Blank } else { Held::Sha256(sha256_hex(image)) }
}

/// Nothing but the erased fill (`0xFF`) is blank.
fn cart_image_held(image: &[u8]) -> Held {
    held(image.iter().all(|&b| b == 0xFF), image)
}

/// A freshly formatted pak is blank.
pub fn pak_image_held(image: &[u8]) -> Held {
    held(image == fn64_runtime::ControllerPak::new().raw_image(), image)
}

/// A missing file is blank.
fn file_held(path: &Path, image_held: impl FnOnce(&[u8]) -> Held) -> io::Result<Held> {
    match fs::read(path) {
        Ok(bytes) => Ok(image_held(&bytes)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Held::Blank),
        Err(err) => Err(err),
    }
}

pub fn cart_held(path: &Path) -> io::Result<Held> {
    file_held(path, cart_image_held)
}

pub fn pak_held(path: &Path) -> io::Result<Held> {
    file_held(path, pak_image_held)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_boot_harness::save_file::{save_path_for_sha, write_atomic, ControllerPakFile};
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
        assert_eq!(cart_held(&path).unwrap(), Held::Blank, "no file yet");
        let counts = Arc::new(SaveCounts::default());
        let (mut first, found) = open_cart(&path, fn64_runtime::SaveType::Eeprom4k, counts.clone()).unwrap();
        assert_eq!(found, Held::Blank);
        assert_eq!(first.len(), 512);
        assert_eq!(cart_held(&path).unwrap(), Held::Blank, "a fresh store is the erased fill");
        first.write_from(8, &[1, 2, 3]);
        drop(first);
        let on_disk = sha256_hex(&fs::read(&path).unwrap());
        assert_eq!(cart_held(&path).unwrap(), Held::Sha256(on_disk.clone()), "written through before any flush");
        assert_eq!(counts.writes.load(Ordering::Relaxed), 1);

        let again = Arc::new(SaveCounts::default());
        let (mut second, found) = open_cart(&path, fn64_runtime::SaveType::Eeprom4k, again.clone()).unwrap();
        assert_eq!((found, again.reads.load(Ordering::Relaxed)), (Held::Sha256(on_disk), 0));
        let mut buf = [0u8; 4];
        second.read_into(7, &mut buf);
        assert_eq!(buf, [0xFF, 1, 2, 3]);
        assert_eq!(again.reads.load(Ordering::Relaxed), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_mismatched_short_save_is_refused_without_modifying_it() {
        let dir = scratch("short");
        let path = save_path_for_sha(&dir, SHA);
        fs::create_dir_all(&dir).unwrap();
        let counts = Arc::new(SaveCounts::default());
        for bytes in [vec![], vec![1; 511], vec![0xFF; 3]] {
            fs::write(&path, &bytes).unwrap();
            let Err(err) = open_cart(&path, fn64_runtime::SaveType::Eeprom4k, counts.clone()) else {
                panic!("a short existing file of {} bytes must be refused", bytes.len());
            };
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(fs::read(&path).unwrap(), bytes, "existing file must remain untouched");
        }
        assert_eq!(counts.reads.load(Ordering::Relaxed), 0);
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
        fs::create_dir_all(&dir).unwrap();
        let (file, mut pak) = ControllerPakFile::open(&dir, SHA).unwrap();
        assert_eq!(pak_held(file.path()).unwrap(), Held::Blank, "no image yet");
        pak.persist(|image| write_atomic(file.path(), image)).unwrap();
        assert_eq!(pak_held(file.path()).unwrap(), Held::Blank, "a formatted, unused pak");
        pak.raw_write_block(0x40, &[0x5A; 32]).unwrap();
        pak.persist(|image| write_atomic(file.path(), image)).unwrap();
        assert_eq!(pak_held(file.path()).unwrap(), Held::Sha256(sha256_hex(pak.raw_image())));
        drop(file);
        let (_file, reloaded) = ControllerPakFile::open(&dir, SHA).unwrap();
        assert_eq!(reloaded.raw_image(), pak.raw_image());
        fs::remove_dir_all(&dir).unwrap();
    }
}
