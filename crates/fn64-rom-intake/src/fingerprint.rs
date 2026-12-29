//! Library identity without boot discovery or an expanded image allocation.
use super::*;
use sha2::{Digest, Sha256};
use std::io::Read;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RomFingerprint {
    pub sha256: String,
    pub header: [u8; 64],
    pub source_order: RomByteOrder,
    pub len: usize,
}

struct Fingerprinter {
    hash: Sha256,
    header: [u8; 64],
    len: usize,
    order: Option<RomByteOrder>,
    pending: Vec<u8>,
}

impl Fingerprinter {
    fn update(&mut self, chunk: &[u8]) -> Result<(), RomIntakeError> {
        self.pending.extend_from_slice(chunk);
        let aligned = self.pending.len() & !3;
        if aligned == 0 {
            return Ok(());
        }
        let words = &mut self.pending[..aligned];
        let order = match self.order {
            Some(order) => order,
            None => *self
                .order
                .insert(byte_order(words[..4].try_into().unwrap())?),
        };
        normalize_words(words, order);
        if self.len < self.header.len() {
            let n = words.len().min(self.header.len() - self.len);
            self.header[self.len..self.len + n].copy_from_slice(&words[..n]);
        }
        self.hash.update(&*words);
        self.len += aligned;
        self.pending.drain(..aligned);
        Ok(())
    }

    fn finish(mut self) -> Result<RomFingerprint, RomIntakeError> {
        let len = self.len + self.pending.len();
        validate_length(len)?;
        let source_order = self.order.expect("validated image contains a word");
        let padded_len = normalized_length(len, source_order)?;
        if padded_len != len {
            self.pending.resize(4, 0);
            self.hash.update(&self.pending);
        }
        Ok(RomFingerprint {
            sha256: format!("{:x}", self.hash.finalize()),
            header: self.header,
            len: padded_len,
            source_order,
        })
    }
}

/// Returns `None` on cancellation. Only the bounded ZIP container is buffered.
pub fn fingerprint_rom_file(
    path: &Path,
    cancelled: impl Fn() -> bool,
) -> Result<Option<RomFingerprint>, RomIntakeError> {
    if cancelled() {
        return Ok(None);
    }
    let io = |source| RomIntakeError::Io {
        path: path.to_owned(),
        source,
    };
    let mut file = archive::open_regular_file_nonblocking(path)?;
    let len = file.metadata().map_err(io)?.len();
    let limit_error = |limit_bytes| RomIntakeError::ExceedsSizeLimit {
        limit_bytes,
        context: path.display().to_string(),
    };
    if len > MAX_CONTAINER as u64 {
        return Err(limit_error(MAX_CONTAINER));
    }
    if len < 6 {
        return Err(RomIntakeError::TooSmall { len: len as usize });
    }
    let mut prefix = [0; 6];
    file.read_exact(&mut prefix).map_err(io)?;
    let mut fingerprint = Fingerprinter {
        hash: Sha256::new(),
        header: [0; 64],
        len: 0,
        order: None,
        pending: Vec::with_capacity(CHUNK + 3),
    };
    let mut buf = vec![0; CHUNK];
    if is_zip(&prefix) {
        let mut raw = Vec::with_capacity(len as usize);
        raw.extend_from_slice(&prefix);
        loop {
            if cancelled() {
                return Ok(None);
            }
            let cap = CHUNK.min(MAX_CONTAINER + 1 - raw.len());
            let n = file.read(&mut buf[..cap]).map_err(io)?;
            if n == 0 {
                break;
            }
            if raw.len() + n > MAX_CONTAINER {
                return Err(limit_error(MAX_CONTAINER));
            }
            raw.extend_from_slice(&buf[..n]);
        }
        if !archive::stream_zip_rom(&raw, &cancelled, |bytes| fingerprint.update(bytes))? {
            return Ok(None);
        }
    } else {
        if prefix == MAGIC_7Z {
            return Err(RomIntakeError::UnsupportedArchiveFormat {
                format: "7z",
                hint: "Extract the .7z first, then open the ROM or a single-game ZIP.",
            });
        }
        let input = prefix.as_slice().chain(file);
        let mut reader: Box<dyn Read + '_> = if prefix.starts_with(&MAGIC_GZIP) {
            Box::new(flate2::read::MultiGzDecoder::new(
                input.take(MAX_CONTAINER as u64),
            ))
        } else {
            validate_length(len as usize)?;
            Box::new(input)
        };
        let mut total = 0;
        loop {
            if cancelled() {
                return Ok(None);
            }
            let cap = CHUNK.min(MAX_ROM_BYTES + 1 - total);
            let n = reader.read(&mut buf[..cap]).map_err(io)?;
            if n == 0 {
                break;
            }
            total += n;
            if total > MAX_ROM_BYTES {
                return Err(limit_error(MAX_ROM_BYTES));
            }
            fingerprint.update(&buf[..n])?;
        }
    }
    if cancelled() {
        return Ok(None);
    }
    fingerprint.finish().map(Some)
}
