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

use crate::{CHUNK, MAX_CONTAINER, MAX_ROM_BYTES};
use crc32fast::Hasher as Crc32Hasher;
use flate2::read::MultiGzDecoder;
use flate2::{Decompress, FlushDecompress, Status};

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
        let n = limited
            .read(&mut chunk)
            .map_err(|source| RomIntakeError::Io {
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

const ROM_RECORD_LIMIT: usize = 256;
const TOTAL_LIMIT: u64 = MAX_ROM_BYTES as u64 + 32 * 1024 * 1024;
const NAME_LIMIT: usize = 1024;
const COMPONENT_LIMIT: usize = 32;

fn corrupt(reason: &str) -> RomIntakeError {
    RomIntakeError::ArchiveCorrupt(reason.into())
}

fn take<'a>(bytes: &mut &'a [u8], len: usize) -> Result<&'a [u8], RomIntakeError> {
    let (field, rest) = bytes
        .split_at_checked(len)
        .ok_or_else(|| corrupt("truncated ZIP record"))?;
    *bytes = rest;
    Ok(field)
}

fn extras(mut fields: &[u8]) -> Result<(), RomIntakeError> {
    while !fields.is_empty() {
        let header = take(&mut fields, 4)?;
        if read_u16_le(header, 0) == Some(1) {
            return Err(corrupt("ZIP64 is unsupported"));
        }
        take(&mut fields, read_u16_le(header, 2).unwrap() as usize)?;
    }
    Ok(())
}

fn is_rom_name(
    name: &[u8],
    flags: u16,
    host: u16,
    attrs: u32,
    size: u32,
) -> Result<bool, RomIntakeError> {
    if name.len() > NAME_LIMIT
        || name.iter().any(|b| b.is_ascii_control() || *b == b':')
        || (flags & 0x800 != 0 && std::str::from_utf8(name).is_err())
    {
        return Err(corrupt("invalid ZIP filename"));
    }
    let directory = name.ends_with(b"/") || name.ends_with(b"\\");
    if (directory && size != 0) || (!directory && attrs & 0x10 != 0) {
        return Err(corrupt("invalid ZIP directory"));
    }
    inspection::validate_external_attrs("", host, attrs, directory)
        .map_err(|_| corrupt("ZIP links and special files are unsupported"))?;
    let path = &name[..name.len() - usize::from(directory)];
    let mut ignored = directory;
    let mut leaf = &[][..];
    for (i, part) in path.split(|b| matches!(b, b'/' | b'\\')).enumerate() {
        if i >= COMPONENT_LIMIT || matches!(part, b"" | b"." | b"..") {
            return Err(corrupt("unsafe ZIP path"));
        }
        ignored |= matches!(part, b"__MACOSX" | b".DS_Store") || part.starts_with(b"._");
        leaf = part;
    }
    Ok(!ignored
        && leaf.len() > 4
        && [b".z64", b".v64", b".n64"]
            .iter()
            .any(|suffix| leaf[leaf.len() - 4..].eq_ignore_ascii_case(*suffix)))
}

struct ZipEntry<'a> {
    name: &'a [u8],
    rom: bool,
    offset: usize,
    method: u16,
    flags: u16,
    crc: u32,
    compressed: u32,
    expanded: u32,
}

impl<'a> ZipEntry<'a> {
    fn parse(directory: &mut &'a [u8]) -> Result<Self, RomIntakeError> {
        let header = take(directory, 46)?;
        if read_u32_le(header, 0) != Some(ZIP_CENTRAL_DIR_SIG) || read_u16_le(header, 34) != Some(0)
        {
            return Err(corrupt("invalid or split ZIP central directory"));
        }
        let flags = read_u16_le(header, 8).unwrap();
        let method = read_u16_le(header, 10).unwrap();
        if flags & 0x41 != 0 {
            return Err(corrupt(
                "encrypted ZIP files are unsupported. Open an unencrypted copy.",
            ));
        }
        let allowed = match method {
            ZIP_METHOD_STORED => 0x808,
            ZIP_METHOD_DEFLATE => 0x80e,
            other => {
                return Err(corrupt(&format!(
                    "unsupported ZIP compression method {other}. Use Stored or Deflate."
                )))
            }
        };
        if flags & !allowed != 0 {
            return Err(corrupt("unsupported ZIP flags"));
        }
        let compressed = read_u32_le(header, 20).unwrap();
        let expanded = read_u32_le(header, 24).unwrap();
        let offset = read_u32_le(header, 42).unwrap();
        if [compressed, expanded, offset].contains(&u32::MAX) {
            return Err(corrupt("ZIP64 is unsupported"));
        }
        if expanded as usize > MAX_ROM_BYTES {
            return Err(RomIntakeError::ExceedsSizeLimit {
                limit_bytes: MAX_ROM_BYTES,
                context: "ZIP member".into(),
            });
        }
        if u64::from(expanded) > u64::from(compressed) * inspection::MAX_ZIP_EXPANSION_RATIO {
            return Err(corrupt("ZIP expansion exceeds 100:1"));
        }
        if method == ZIP_METHOD_STORED && compressed != expanded {
            return Err(corrupt("inconsistent Stored ZIP lengths"));
        }
        let name = take(directory, read_u16_le(header, 28).unwrap() as usize)?;
        let rom = is_rom_name(
            name,
            flags,
            read_u16_le(header, 4).unwrap(),
            read_u32_le(header, 38).unwrap(),
            expanded,
        )?;
        extras(take(directory, read_u16_le(header, 30).unwrap() as usize)?)?;
        take(directory, read_u16_le(header, 32).unwrap() as usize)?;
        Ok(Self {
            name,
            rom,
            offset: offset as usize,
            method,
            flags,
            crc: read_u32_le(header, 16).unwrap(),
            compressed,
            expanded,
        })
    }

    // Each record owns exactly the span up to the next local header or directory.
    fn payload(&self, mut span: &'a [u8]) -> Result<&'a [u8], RomIntakeError> {
        let header = take(&mut span, 30)?;
        if read_u32_le(header, 0) != Some(ZIP_LOCAL_HEADER_SIG)
            || read_u16_le(header, 6) != Some(self.flags)
            || read_u16_le(header, 8) != Some(self.method)
            || take(&mut span, read_u16_le(header, 26).unwrap() as usize)? != self.name
        {
            return Err(corrupt("ZIP local header differs from directory"));
        }
        extras(take(&mut span, read_u16_le(header, 28).unwrap() as usize)?)?;
        let payload = take(&mut span, self.compressed as usize)?;
        let descriptor = self.flags & 8 != 0;
        if descriptor && span.len() == 16 && read_u32_le(span, 0) == Some(0x0807_4b50) {
            span = &span[4..];
        }
        if span.len() != if descriptor { 12 } else { 0 } {
            return Err(corrupt("unexpected ZIP record boundary"));
        }
        for (i, expected) in [self.crc, self.compressed, self.expanded]
            .into_iter()
            .enumerate()
        {
            let local = read_u32_le(header, 14 + 4 * i).unwrap();
            if (local != expected && !(descriptor && local == 0))
                || (descriptor && read_u32_le(span, 4 * i) != Some(expected))
            {
                return Err(corrupt("inconsistent ZIP checksum or size"));
            }
        }
        Ok(payload)
    }
}

fn select_zip_rom(raw: &[u8]) -> Result<(ZipEntry<'_>, &[u8]), RomIntakeError> {
    if raw.len() > MAX_CONTAINER {
        return Err(RomIntakeError::ExceedsSizeLimit {
            limit_bytes: MAX_CONTAINER,
            context: "ZIP".into(),
        });
    }
    let end = raw
        .len()
        .checked_sub(22)
        .ok_or_else(|| corrupt("truncated ZIP"))?;
    let pos = (end.saturating_sub(65535)..=end)
        .rev()
        .find(|&i| {
            read_u32_le(raw, i) == Some(ZIP_EOCD_SIG)
                && read_u16_le(raw, i + 20) == Some((end - i) as u16)
                && u64::from(read_u32_le(raw, i + 16).unwrap())
                    + u64::from(read_u32_le(raw, i + 12).unwrap())
                    == i as u64
        })
        .ok_or_else(|| corrupt("missing or invalid ZIP end record"))?;
    let count = read_u16_le(raw, pos + 10).unwrap() as usize;
    let start = read_u32_le(raw, pos + 16).unwrap() as usize;
    if read_u32_le(raw, pos + 4) != Some(0)
        || read_u16_le(raw, pos + 8) != Some(count as u16)
        || (pos >= 20 && read_u32_le(raw, pos - 20) == Some(0x0706_4b50))
    {
        return Err(corrupt("split archives and ZIP64 are unsupported"));
    }
    if count > ROM_RECORD_LIMIT || pos - start > inspection::MAX_ZIP_CENTRAL_DIR_BYTES {
        return Err(corrupt("ZIP directory exceeds its size or entry limit"));
    }
    let mut directory = &raw[start..pos];
    let mut entries = Vec::with_capacity(count);
    let mut total = 0u64;
    for _ in 0..count {
        let entry = ZipEntry::parse(&mut directory)?;
        total = total
            .checked_add(u64::from(entry.expanded))
            .filter(|&n| n <= TOTAL_LIMIT)
            .ok_or_else(|| corrupt("ZIP contents exceed 160 MiB"))?;
        entries.push(entry);
    }
    entries.sort_unstable_by_key(|e| e.offset);
    if !directory.is_empty() || entries.first().map_or(start, |e| e.offset) != 0 {
        return Err(corrupt("unexpected data in ZIP"));
    }
    let mut selected = None;
    let mut names = Vec::new();
    let mut boundary = start;
    for entry in entries.into_iter().rev() {
        let span = raw
            .get(entry.offset..boundary)
            .ok_or_else(|| corrupt("overlapping ZIP entries"))?;
        boundary = entry.offset;
        let payload = entry.payload(span)?;
        if entry.rom {
            names.push(
                String::from_utf8_lossy(entry.name)
                    .chars()
                    .take(80)
                    .collect(),
            );
            selected = Some((entry, payload));
        }
    }
    if names.len() > 1 {
        return Err(RomIntakeError::AmbiguousArchive { entries: names });
    }
    selected.ok_or(RomIntakeError::ArchiveEmpty)
}

/// The sink is provisional until the entire original byte stream passes CRC.
pub(super) fn stream_zip_rom(
    raw: &[u8],
    cancelled: impl Fn() -> bool,
    mut sink: impl FnMut(&[u8]) -> Result<(), RomIntakeError>,
) -> Result<bool, RomIntakeError> {
    let (entry, input) = select_zip_rom(raw)?;
    let mut crc = Crc32Hasher::new();
    let mut emit = |bytes: &[u8]| {
        crc.update(bytes);
        sink(bytes)
    };
    if entry.method == ZIP_METHOD_STORED {
        for bytes in input.chunks(CHUNK) {
            if cancelled() {
                return Ok(false);
            }
            emit(bytes)?;
        }
    } else {
        let mut decoder = Decompress::new(false);
        let mut buffer = vec![0; CHUNK];
        let limit = entry.expanded as usize;
        loop {
            if cancelled() {
                return Ok(false);
            }
            let offset = decoder.total_in() as usize;
            let produced = decoder.total_out() as usize;
            let cap = CHUNK.min(limit + 1 - produced);
            let status = decoder
                .decompress(
                    &input[offset..input.len().min(offset + CHUNK)],
                    &mut buffer[..cap],
                    FlushDecompress::None,
                )
                .map_err(|_| corrupt("invalid ZIP Deflate stream"))?;
            let end = decoder.total_out() as usize;
            if end > limit {
                return Err(RomIntakeError::ExceedsSizeLimit {
                    limit_bytes: limit,
                    context: "ZIP member".into(),
                });
            }
            if end > produced {
                emit(&buffer[..end - produced])?;
            }
            if status == Status::StreamEnd {
                if decoder.total_in() as usize != input.len() || end != limit {
                    return Err(corrupt("ZIP stream length mismatch"));
                }
                break;
            }
            if decoder.total_in() as usize == offset && end == produced {
                return Err(corrupt("incomplete ZIP Deflate stream"));
            }
        }
    }
    if crc.finalize() != entry.crc {
        return Err(corrupt("ZIP CRC-32 mismatch"));
    }
    Ok(true)
}

pub(super) fn extract_zip_rom(raw: &[u8]) -> Result<Vec<u8>, RomIntakeError> {
    let mut image = Vec::new();
    stream_zip_rom(
        raw,
        || false,
        |chunk| {
            image.extend_from_slice(chunk);
            Ok(())
        },
    )?;
    Ok(image)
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

#[cfg(test)]
mod zip_tests;
