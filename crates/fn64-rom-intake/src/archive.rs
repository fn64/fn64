//! Bounded, non-blocking file opening and safe `.zip` / `.gz` archive extraction.
//!
//! Provenance (clean-room public format specifications):
//! - ZIP local header, central directory, and EOCD structures: PKWARE APPNOTE 6.3.x.
//! - Gzip framing and multi-member streams: RFC 1952 (via MIT/Apache `flate2`).
//! - CRC-32 verification: IEEE 802.3 polynomial (via MIT/Apache `crc32fast`).
//!
//! Security invariants enforced here:
//! - Opens files with `O_NONBLOCK | O_NOCTTY` on Unix and checks `fstat`
//!   `is_file()` BEFORE reading, so pointing intake at a FIFO/pipe/device never
//!   blocks the UI thread.
//! - Enforces a strict decompressed byte ceiling (`max_bytes`, 128 MiB for N64)
//!   while streaming decompression so zip/gzip bombs fail immediately without
//!   unbounded allocation.
//! - Ignores macOS archive metadata (`__MACOSX/` and `._*` AppleDouble entries).

pub mod inspection;

use std::fs::{File, OpenOptions};
use std::io::{Cursor, Read};
use std::path::Path;

use crc32fast::Hasher as Crc32Hasher;
use flate2::read::{DeflateDecoder, MultiGzDecoder};

use crate::RomIntakeError;

const ZIP_LOCAL_HEADER_SIG: u32 = 0x0403_4b50;
const ZIP_CENTRAL_DIR_SIG: u32 = 0x0201_4b50;
const ZIP_EOCD_SIG: u32 = 0x0605_4b50;
const ZIP_METHOD_STORED: u16 = 0;
const ZIP_METHOD_DEFLATE: u16 = 8;

/// Open `path` without blocking on FIFOs/devices and verify the opened
/// descriptor refers to an ordinary regular file.
pub(crate) fn open_regular_file_nonblocking(path: &Path) -> Result<File, RomIntakeError> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let file = opts.open(path).map_err(|source| RomIntakeError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let meta = file.metadata().map_err(|source| RomIntakeError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !meta.file_type().is_file() {
        return Err(RomIntakeError::NotRegularFile {
            path: path.to_path_buf(),
        });
    }
    Ok(file)
}

/// Read at most `max_bytes` from a file, returning [`RomIntakeError::Io`] on
/// read errors and [`RomIntakeError::ExceedsSizeLimit`] as soon as byte
/// `max_bytes + 1` appears.
pub(crate) fn read_file_bounded(
    file: File,
    path: &Path,
    max_bytes: usize,
) -> Result<Vec<u8>, RomIntakeError> {
    let mut out = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    let mut limited = file.take(limit);
    let mut chunk = [0u8; 64 * 1024];
    loop {
        let n = limited.read(&mut chunk).map_err(|source| RomIntakeError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if n == 0 {
            break;
        }
        if out.len() + n > max_bytes {
            return Err(RomIntakeError::ExceedsSizeLimit {
                limit_bytes: max_bytes,
                context: path.display().to_string(),
            });
        }
        out.extend_from_slice(&chunk[..n]);
    }
    Ok(out)
}

/// Read at most `max_bytes` from a decompressor stream, failing with
/// [`RomIntakeError::ExceedsSizeLimit`] as soon as byte `max_bytes + 1` appears.
pub(crate) fn read_stream_bounded(
    reader: impl Read,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, RomIntakeError> {
    let mut out = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    let mut limited = reader.take(limit);
    let mut chunk = [0u8; 64 * 1024];
    loop {
        let n = limited.read(&mut chunk).map_err(|source| {
            RomIntakeError::ArchiveCorrupt(format!("failed reading {label}: {source}"))
        })?;
        if n == 0 {
            break;
        }
        if out.len() + n > max_bytes {
            return Err(RomIntakeError::ExceedsSizeLimit {
                limit_bytes: max_bytes,
                context: label.to_owned(),
            });
        }
        out.extend_from_slice(&chunk[..n]);
    }
    Ok(out)
}

/// Decompress a `.gz` byte slice (including multi-member gzip streams) with a
/// strict streaming ceiling of `max_bytes`.
pub(crate) fn extract_gzip(raw: &[u8], max_bytes: usize) -> Result<Vec<u8>, RomIntakeError> {
    let decoder = MultiGzDecoder::new(Cursor::new(raw));
    read_stream_bounded(decoder, max_bytes, "gzip stream")
}

fn read_u16_le(buf: &[u8], off: usize) -> Option<u16> {
    let slice = buf.get(off..off + 2)?;
    Some(u16::from_le_bytes(slice.try_into().ok()?))
}

fn read_u32_le(buf: &[u8], off: usize) -> Option<u32> {
    let slice = buf.get(off..off + 4)?;
    Some(u32::from_le_bytes(slice.try_into().ok()?))
}

/// True for macOS metadata entries (`__MACOSX/...` or AppleDouble `._*`) that
/// should be skipped when scanning a `.zip` for the cartridge ROM.
fn is_macos_junk_entry(name: &str) -> bool {
    let normalized = name.replace('\\', "/");
    for component in normalized.split('/').filter(|c| !c.is_empty()) {
        if component == "__MACOSX" || component.starts_with("._") {
            return true;
        }
    }
    normalized == ".DS_Store" || normalized.ends_with("/.DS_Store")
}

struct ZipEntry {
    name: String,
    flags: u16,
    method: u16,
    expected_crc32: u32,
    compressed_size: u32,
    uncompressed_size: u32,
    local_header_offset: u32,
}

/// Extract the single ROM candidate from a `.zip` archive in memory, verifying
/// CRC-32, rejecting zip bombs beyond `max_bytes`, ignoring `__MACOSX/` and
/// `._*` junk entries, and rejecting encrypted or ambiguous multi-file archives.
pub(crate) fn extract_zip_rom(raw: &[u8], max_bytes: usize) -> Result<Vec<u8>, RomIntakeError> {
    if raw.len() < 22 {
        return Err(RomIntakeError::ArchiveCorrupt(
            "zip archive too small to contain an end-of-central-directory record".into(),
        ));
    }

    // Locate EOCD scanning backward within the maximum 65535-byte comment tail.
    let search_start = raw.len().saturating_sub(22 + 65535);
    let mut eocd_off = None;
    for pos in (search_start..=raw.len() - 22).rev() {
        if read_u32_le(raw, pos) == Some(ZIP_EOCD_SIG) {
            let comment_len = read_u16_le(raw, pos + 20).unwrap_or(0) as usize;
            if pos + 22 + comment_len == raw.len() {
                eocd_off = Some(pos);
                break;
            }
        }
    }
    let eocd_off = eocd_off.ok_or_else(|| {
        RomIntakeError::ArchiveCorrupt("missing ZIP end-of-central-directory record".into())
    })?;

    let disk_num = read_u16_le(raw, eocd_off + 4).unwrap();
    let cd_disk = read_u16_le(raw, eocd_off + 6).unwrap();
    if disk_num != 0 || cd_disk != 0 {
        return Err(RomIntakeError::ArchiveCorrupt(
            "multi-disk ZIP archives are not supported".into(),
        ));
    }
    let entry_count = read_u16_le(raw, eocd_off + 10).unwrap();
    let cd_size = read_u32_le(raw, eocd_off + 12).unwrap();
    let cd_offset = read_u32_le(raw, eocd_off + 16).unwrap();
    if entry_count == u16::MAX || cd_size == u32::MAX || cd_offset == u32::MAX {
        return Err(RomIntakeError::ArchiveCorrupt(
            "ZIP64 archives are not supported for N64 ROMs (128 MiB ceiling)".into(),
        ));
    }
    let cd_start = cd_offset as usize;
    let cd_end = cd_start
        .checked_add(cd_size as usize)
        .filter(|&end| end <= eocd_off)
        .ok_or_else(|| {
            RomIntakeError::ArchiveCorrupt("ZIP central directory bounds out of range".into())
        })?;

    let mut entries = Vec::new();
    let mut cursor = cd_start;
    for _ in 0..entry_count {
        if cursor + 46 > cd_end || read_u32_le(raw, cursor) != Some(ZIP_CENTRAL_DIR_SIG) {
            return Err(RomIntakeError::ArchiveCorrupt(
                "malformed ZIP central directory header".into(),
            ));
        }
        let flags = read_u16_le(raw, cursor + 8).unwrap();
        let method = read_u16_le(raw, cursor + 10).unwrap();
        let expected_crc32 = read_u32_le(raw, cursor + 16).unwrap();
        let compressed_size = read_u32_le(raw, cursor + 20).unwrap();
        let uncompressed_size = read_u32_le(raw, cursor + 24).unwrap();
        let name_len = read_u16_le(raw, cursor + 28).unwrap() as usize;
        let extra_len = read_u16_le(raw, cursor + 30).unwrap() as usize;
        let comment_len = read_u16_le(raw, cursor + 32).unwrap() as usize;
        let local_header_offset = read_u32_le(raw, cursor + 42).unwrap();
        let name_start = cursor + 46;
        let name_end = name_start + name_len;
        let next = name_end + extra_len + comment_len;
        if next > cd_end {
            return Err(RomIntakeError::ArchiveCorrupt(
                "ZIP central directory entry truncated".into(),
            ));
        }
        let name = String::from_utf8_lossy(&raw[name_start..name_end]).into_owned();
        cursor = next;

        // Skip directory placeholders and macOS archive metadata.
        if name.ends_with('/') || name.ends_with('\\') || is_macos_junk_entry(&name) {
            continue;
        }
        entries.push(ZipEntry {
            name,
            flags,
            method,
            expected_crc32,
            compressed_size,
            uncompressed_size,
            local_header_offset,
        });
    }

    if entries.is_empty() {
        return Err(RomIntakeError::ArchiveEmpty);
    }

    // If multiple files remain (e.g. a ROM plus a readme.txt), prefer entries
    // with an N64 ROM extension; reject if 0 or >1 ROM entries match.
    let selected = if entries.len() == 1 {
        &entries[0]
    } else {
        let rom_named: Vec<&ZipEntry> = entries
            .iter()
            .filter(|e| {
                Path::new(&e.name)
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| {
                        matches!(
                            ext.to_ascii_lowercase().as_str(),
                            "z64" | "v64" | "n64" | "rom"
                        )
                    })
            })
            .collect();
        if rom_named.len() == 1 {
            rom_named[0]
        } else {
            let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
            return Err(RomIntakeError::AmbiguousArchive {
                entries: names.into_iter().map(str::to_owned).collect(),
            });
        }
    };

    if selected.flags & 0x0001 != 0 {
        return Err(RomIntakeError::ArchiveCorrupt(format!(
            "ZIP entry {:?} is encrypted",
            selected.name
        )));
    }
    if selected.compressed_size == u32::MAX || selected.uncompressed_size == u32::MAX {
        return Err(RomIntakeError::ExceedsSizeLimit {
            limit_bytes: max_bytes,
            context: format!("ZIP entry {:?}", selected.name),
        });
    }
    if selected.uncompressed_size as usize > max_bytes {
        return Err(RomIntakeError::ExceedsSizeLimit {
            limit_bytes: max_bytes,
            context: format!("ZIP entry {:?}", selected.name),
        });
    }

    let lfh = selected.local_header_offset as usize;
    if lfh + 30 > raw.len() || read_u32_le(raw, lfh) != Some(ZIP_LOCAL_HEADER_SIG) {
        return Err(RomIntakeError::ArchiveCorrupt(format!(
            "invalid local file header for ZIP entry {:?}",
            selected.name
        )));
    }
    let lfh_name_len = read_u16_le(raw, lfh + 26).unwrap() as usize;
    let lfh_extra_len = read_u16_le(raw, lfh + 28).unwrap() as usize;
    let data_start = lfh
        .checked_add(30)
        .and_then(|v| v.checked_add(lfh_name_len))
        .and_then(|v| v.checked_add(lfh_extra_len))
        .ok_or_else(|| RomIntakeError::ArchiveCorrupt("ZIP local header offset overflow".into()))?;
    let data_end = data_start
        .checked_add(selected.compressed_size as usize)
        .filter(|&end| end <= raw.len())
        .ok_or_else(|| {
            RomIntakeError::ArchiveCorrupt(format!(
                "ZIP entry {:?} compressed payload out of bounds",
                selected.name
            ))
        })?;
    let compressed = &raw[data_start..data_end];

    let payload = match selected.method {
        ZIP_METHOD_STORED => {
            if compressed.len() > max_bytes {
                return Err(RomIntakeError::ExceedsSizeLimit {
                    limit_bytes: max_bytes,
                    context: format!("ZIP entry {:?}", selected.name),
                });
            }
            compressed.to_vec()
        }
        ZIP_METHOD_DEFLATE => {
            let decoder = DeflateDecoder::new(Cursor::new(compressed));
            read_stream_bounded(decoder, max_bytes, &format!("ZIP entry {:?}", selected.name))?
        }
        other => {
            return Err(RomIntakeError::ArchiveCorrupt(format!(
                "ZIP entry {:?} uses unsupported compression method {other} (expected Stored=0 or Deflate=8)",
                selected.name
            )));
        }
    };

    if payload.len() != selected.uncompressed_size as usize {
        return Err(RomIntakeError::ArchiveCorrupt(format!(
            "ZIP entry {:?} decompressed to {} bytes, expected {}",
            selected.name,
            payload.len(),
            selected.uncompressed_size
        )));
    }
    let mut crc = Crc32Hasher::new();
    crc.update(&payload);
    let actual_crc = crc.finalize();
    if actual_crc != selected.expected_crc32 {
        return Err(RomIntakeError::ArchiveCorrupt(format!(
            "ZIP entry {:?} CRC-32 mismatch (expected {:#010x}, got {:#010x})",
            selected.name, selected.expected_crc32, actual_crc
        )));
    }
    Ok(payload)
}

/// Fsync a directory after an atomic file install.
pub(crate) fn sync_dir(dir: &Path) {
    if let Ok(handle) = File::open(dir) {
        let _ = handle.sync_all();
    }
}

/// Helper used by tests to read a small file cleanly.
#[cfg(test)]
pub(crate) fn build_test_zip(entries: &[(&str, &[u8], u16)]) -> std::io::Result<Vec<u8>> {
    build_test_zip_with_options(entries, false, None)
}

#[cfg(test)]
pub(crate) fn build_test_zip_with_options(
    entries: &[(&str, &[u8], u16)],
    data_descriptor: bool,
    forged_uncompressed_size: Option<u32>,
) -> std::io::Result<Vec<u8>> {
    use flate2::write::DeflateEncoder;
    use flate2::Compression;
    use std::io::Write;

    let mut out = Vec::new();
    let mut cd = Vec::new();
    let flags: u16 = if data_descriptor { 0x0008 } else { 0 };

    for &(name, data, method) in entries {
        let mut crc = Crc32Hasher::new();
        crc.update(data);
        let crc32 = crc.finalize();
        let compressed = match method {
            ZIP_METHOD_STORED => data.to_vec(),
            ZIP_METHOD_DEFLATE => {
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::fast());
                enc.write_all(data)?;
                enc.finish()?
            }
            _ => unreachable!(),
        };
        let declared_uncomp = forged_uncompressed_size.unwrap_or(data.len() as u32);
        let local_off = out.len() as u32;
        let name_bytes = name.as_bytes();
        // Local file header (with optional data-descriptor zeros like macOS Finder)
        out.extend_from_slice(&ZIP_LOCAL_HEADER_SIG.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // time
        out.extend_from_slice(&0u16.to_le_bytes()); // date
        if data_descriptor {
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
        } else {
            out.extend_from_slice(&crc32.to_le_bytes());
            out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            out.extend_from_slice(&declared_uncomp.to_le_bytes());
        }
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&compressed);
        if data_descriptor {
            out.extend_from_slice(&0x0807_4b50u32.to_le_bytes());
            out.extend_from_slice(&crc32.to_le_bytes());
            out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            out.extend_from_slice(&declared_uncomp.to_le_bytes());
        }

        // Central directory header (always carries real CRC & sizes)
        cd.extend_from_slice(&ZIP_CENTRAL_DIR_SIG.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes()); // version made by
        cd.extend_from_slice(&20u16.to_le_bytes()); // version needed
        cd.extend_from_slice(&flags.to_le_bytes());
        cd.extend_from_slice(&method.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes()); // time
        cd.extend_from_slice(&0u16.to_le_bytes()); // date
        cd.extend_from_slice(&crc32.to_le_bytes());
        cd.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        cd.extend_from_slice(&declared_uncomp.to_le_bytes());
        cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes()); // extra
        cd.extend_from_slice(&0u16.to_le_bytes()); // comment
        cd.extend_from_slice(&0u16.to_le_bytes()); // disk
        cd.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        cd.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        cd.extend_from_slice(&local_off.to_le_bytes());
        cd.extend_from_slice(name_bytes);
    }

    let cd_off = out.len() as u32;
    let cd_len = cd.len() as u32;
    out.extend_from_slice(&cd);

    // EOCD
    out.extend_from_slice(&ZIP_EOCD_SIG.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // disk
    out.extend_from_slice(&0u16.to_le_bytes()); // cd disk
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_len.to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len

    Ok(out)
}
