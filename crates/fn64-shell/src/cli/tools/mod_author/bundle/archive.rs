//! ZIP32 Stored per APPNOTE 4.3.7, 4.3.12 and 4.3.16, as in diagnostics_export.
use super::Result;
use fn64_rom_intake::{zip_crc32, BoundedZipArchive, ZipInspectionLimits};
use std::fs;
use std::io::{Read, Write};
use std::path::Path;

pub(super) const LIMITS: ZipInspectionLimits = ZipInspectionLimits {
    max_container_bytes: 516 << 20,
    max_central_dir_bytes: 2 << 20,
    max_records: 4096,
    max_member_bytes: 65 << 20,
    max_total_expanded_bytes: 512 << 20,
    max_expansion_ratio: 100,
};

pub(super) fn open(path: &Path) -> Result<BoundedZipArchive> {
    if !path.symlink_metadata()?.is_file() {
        return Err("bundle must be a regular file, not a link".into());
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let mut file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > LIMITS.max_container_bytes as u64 {
        return Err("invalid or oversized bundle file".into());
    }
    let mut bytes = vec![0; meta.len() as usize];
    file.read_exact(&mut bytes)?;
    if file.read(&mut [0])? != 0 {
        return Err("bundle size changed during read".into());
    }
    Ok(BoundedZipArchive::from_bytes(bytes, LIMITS)?)
}

pub(super) fn write<'a>(
    mut out: impl Write,
    files: impl IntoIterator<Item = Result<(&'a str, Vec<u8>)>>,
) -> Result<()> {
    let mut directory = Vec::new();
    let mut offset = 0u32;
    let mut count = 0u16;
    for item in files {
        let (name, data) = item?;
        let length = u32::try_from(data.len())?;
        let mut header = Vec::new();
        // Version, flags, Stored, midnight on 1980-01-01.
        for word in [20u16, 0, 0, 0, 33] {
            header.extend(word.to_le_bytes());
        }
        for word in [zip_crc32(&data), length, length] {
            header.extend(word.to_le_bytes());
        }
        header.extend(u16::try_from(name.len())?.to_le_bytes());
        header.extend([0; 2]);
        out.write_all(b"PK\x03\x04")?;
        out.write_all(&header)?;
        out.write_all(name.as_bytes())?;
        out.write_all(&data)?;

        directory.extend(b"PK\x01\x02");
        directory.extend([20, 3]); // Unix creator.
        directory.extend(header);
        directory.extend([0; 6]);
        directory.extend((0o100644u32 << 16).to_le_bytes());
        directory.extend(offset.to_le_bytes());
        directory.extend(name.as_bytes());
        // Payload and path limits keep the whole archive well inside ZIP32.
        offset += 30 + name.len() as u32 + length;
        count += 1;
    }
    out.write_all(&directory)?;
    out.write_all(b"PK\x05\x06\0\0\0\0")?;
    out.write_all(&count.to_le_bytes())?;
    out.write_all(&count.to_le_bytes())?;
    out.write_all(&u32::try_from(directory.len())?.to_le_bytes())?;
    out.write_all(&offset.to_le_bytes())?;
    out.write_all(&[0; 2])?;
    Ok(())
}
