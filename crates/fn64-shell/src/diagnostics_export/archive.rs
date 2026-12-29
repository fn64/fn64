//! ZIP32 Stored, APPNOTE sections 4.3.7, 4.3.12 and 4.3.16.
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) const LIMIT: usize = 1024 * 1024;
const NAMES: [&str; 4] = [
    "build.json",
    "runtime.json",
    "controllers.json",
    "events.jsonl",
];

fn too_large() -> io::Error {
    io::Error::other("diagnostic archive size limit")
}

pub(super) fn stored(members: [Vec<u8>; 4]) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut directory = Vec::new();
    let mut size = 22usize;
    for (name, data) in NAMES.into_iter().zip(members) {
        size = size
            .checked_add(30 + 46 + 2 * name.len())
            .and_then(|s| s.checked_add(data.len()))
            .filter(|s| *s <= LIMIT)
            .ok_or_else(too_large)?;
        let offset = u32::try_from(out.len()).map_err(|_| too_large())?;
        let length = u32::try_from(data.len()).map_err(|_| too_large())?;
        let name_len = u16::try_from(name.len()).map_err(|_| too_large())?;
        let crc = fn64_rom_intake::zip_crc32(&data);
        out.extend(0x04034b50u32.to_le_bytes());
        directory.extend(0x02014b50u32.to_le_bytes());
        directory.extend(20u16.to_le_bytes());
        for header in [&mut out, &mut directory] {
            // Version, flags, Stored, midnight on 1980-01-01.
            for word in [20u16, 0, 0, 0, 33] {
                header.extend(word.to_le_bytes());
            }
            for word in [crc, length, length] {
                header.extend(word.to_le_bytes());
            }
            header.extend(name_len.to_le_bytes());
            header.extend(0u16.to_le_bytes());
        }
        out.extend_from_slice(name.as_bytes());
        out.extend(data);
        directory.extend([0; 10]);
        directory.extend(offset.to_le_bytes());
        directory.extend_from_slice(name.as_bytes());
    }
    let count = u16::try_from(NAMES.len()).map_err(|_| too_large())?;
    let offset = u32::try_from(out.len()).map_err(|_| too_large())?;
    let length = u32::try_from(directory.len()).map_err(|_| too_large())?;
    out.extend(directory);
    out.extend(0x06054b50u32.to_le_bytes());
    out.extend([0; 4]);
    out.extend(count.to_le_bytes());
    out.extend(count.to_le_bytes());
    out.extend(length.to_le_bytes());
    out.extend(offset.to_le_bytes());
    out.extend([0; 2]);
    debug_assert_eq!(size, out.len());
    Ok(out)
}

fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Also reject junctions and other reparse points.
        if metadata.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    metadata.is_symlink()
}

fn prepare_directory(dir: &Path) -> io::Result<()> {
    let mut part = PathBuf::new();
    for component in dir.components() {
        part.push(component);
        if !matches!(component, Component::Normal(_)) {
            continue;
        }
        match fs::create_dir(&part) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e),
        }
        let metadata = fs::symlink_metadata(&part)?;
        if is_link(&metadata) || !metadata.is_dir() {
            return Err(io::Error::other("unsafe report directory"));
        }
    }
    Ok(())
}

pub(super) fn publish(dir: &Path, bytes: &[u8]) -> io::Result<PathBuf> {
    if bytes.len() > LIMIT {
        return Err(too_large());
    }
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs();
    write_report(dir, seconds, |file| file.write_all(bytes))
}

pub(super) fn write_report(
    dir: &Path,
    seconds: u64,
    write: impl FnOnce(&mut fs::File) -> io::Result<()>,
) -> io::Result<PathBuf> {
    let dir = std::path::absolute(dir)?;
    prepare_directory(&dir)?;
    let mut file = tempfile::Builder::new()
        .prefix(".fn64-diagnostics-")
        .tempfile_in(&dir)?;
    write(file.as_file_mut())?;
    file.as_file().sync_all()?;
    let mut temp = file.into_temp_path();
    for counter in 0..1024 {
        let dest = dir.join(format!("fn64-diagnostics-{seconds}-{counter}.zip"));
        match temp.persist_noclobber(&dest) {
            Ok(()) => return Ok(dest),
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
                if is_link(&fs::symlink_metadata(&dest)?) {
                    return Err(io::Error::other("unsafe report destination"));
                }
                temp = e.path;
            }
            Err(e) => return Err(e.error),
        }
    }
    Err(io::Error::other("report name collision limit"))
}
