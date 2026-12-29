//! Raw blocks as emitted by libdragon's level-1 compressor. See
//! https://github.com/lz4/lz4/blob/v1.10.0/doc/lz4_Block_format.md

use sha2::{Digest, Sha256};

/// Only the decoder can produce these bytes. Bootstrap verifies their source
/// against its own cartridge before admitting them as executable memory.
#[derive(Debug, PartialEq, Eq)]
pub struct Lz4RomBlock {
    pub(super) source_len: u32,
    pub(super) source_sha256: [u8; 32],
    bytes: Vec<u8>,
}

impl Lz4RomBlock {
    /// Decode one independent block. The ELF memory size includes any BSS
    /// and is therefore an upper bound, not the expected output length.
    pub fn decode(source: &[u8], limit: usize) -> Option<Self> {
        if source.len() > fn64_cpu_runtime::RDRAM_LEN || limit > fn64_cpu_runtime::RDRAM_LEN {
            return None;
        }
        let mut input = source;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(limit).ok()?;
        let mut last_match = None;
        loop {
            let token = *input.split_off_first()?;
            let literals = length(&mut input, token >> 4)?;
            if bytes.len().checked_add(literals)? > limit {
                return None;
            }
            bytes.extend_from_slice(input.split_off(..literals)?);
            if input.is_empty() {
                if bytes.is_empty()
                    || token & 15 != 0
                    || last_match.is_some_and(|start| literals < 5 || bytes.len() - start < 12)
                {
                    return None;
                }
                break;
            }

            let distance = usize::from(u16::from_le_bytes(input.split_off(..2)?.try_into().ok()?));
            if distance == 0 || distance > bytes.len() {
                return None;
            }
            let count = length(&mut input, token & 15)?.checked_add(4)?;
            if bytes.len().checked_add(count)? > limit {
                return None;
            }
            last_match = Some(bytes.len());
            // A match may read bytes written earlier in that same match.
            for _ in 0..count {
                bytes.push(bytes[bytes.len() - distance]);
            }
        }
        Some(Self {
            source_len: source.len() as u32,
            source_sha256: Sha256::digest(source).into(),
            bytes,
        })
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

fn length(input: &mut &[u8], nibble: u8) -> Option<usize> {
    let mut len = usize::from(nibble);
    if nibble == 15 {
        loop {
            let extra = *input.split_off_first()?;
            len = len.checked_add(usize::from(extra))?;
            if extra != 255 {
                break;
            }
        }
    }
    Some(len)
}
