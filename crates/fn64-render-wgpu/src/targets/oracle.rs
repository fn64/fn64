use std::sync::Arc;

#[cfg(test)]
use super::CandidateColorTarget;
use super::{ColorTargetFormat, ColorTargetKey, TargetError, TargetGeneration};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgba8 {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
    pub alpha: u8,
}

impl Rgba8 {
    pub const fn new(red: u8, green: u8, blue: u8, alpha: u8) -> Self {
        Self {
            red,
            green,
            blue,
            alpha,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceColorBytes {
    pub(super) key: ColorTargetKey,
    pub(super) generation: TargetGeneration,
    pub(super) format: ColorTargetFormat,
    pub(super) bytes: Arc<Vec<u8>>,
}

impl DeviceColorBytes {
    pub const fn key(&self) -> ColorTargetKey {
        self.key
    }

    pub const fn generation(&self) -> TargetGeneration {
        self.generation
    }

    pub const fn format(&self) -> ColorTargetFormat {
        self.format
    }

    pub fn device_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn into_device_bytes(self) -> Box<[u8]> {
        self.into_vec().into_boxed_slice()
    }

    pub(crate) fn into_vec(self) -> Vec<u8> {
        Arc::try_unwrap(self.bytes).unwrap_or_else(|arc| (*arc).clone())
    }

    pub(crate) fn take_vec(&mut self) -> Vec<u8> {
        let arc = core::mem::replace(&mut self.bytes, Arc::new(Vec::new()));
        Arc::try_unwrap(arc).unwrap_or_else(|arc| (*arc).clone())
    }

    pub(crate) fn clone_shared_bytes(&self) -> Arc<Vec<u8>> {
        Arc::clone(&self.bytes)
    }

    pub(crate) fn from_vec_unchecked(
        key: ColorTargetKey,
        generation: TargetGeneration,
        format: ColorTargetFormat,
        bytes: Vec<u8>,
    ) -> Self {
        Self {
            key,
            generation,
            format,
            bytes: Arc::new(bytes),
        }
    }

    /// Checks that the fill's patched device bytes cover the complete target.
    pub(crate) fn new_for_fill(
        key: ColorTargetKey,
        generation: TargetGeneration,
        format: ColorTargetFormat,
        bytes: Vec<u8>,
    ) -> Result<Self, TargetError> {
        let expected = (key.extent().pixels() as usize)
            .checked_mul(format.bytes_per_pixel() as usize)
            .ok_or(TargetError::PixelBufferLengthOverflow {
                pixels: key.extent().pixels() as usize,
                bytes_per_pixel: format.bytes_per_pixel(),
            })?;
        if bytes.len() != expected {
            return Err(TargetError::CompletedByteLengthMismatch {
                key,
                generation,
                expected,
                actual: bytes.len(),
            });
        }
        Ok(Self {
            key,
            generation,
            format,
            bytes: Arc::new(bytes),
        })
    }
}

/// Packs the oracle's color-only pixels with full destination coverage.
/// RGBA16 bit 0 is stored coverage bit 2 (Programming Manual §§15.5.3,
/// 15.5.6, 15.7), so primitive alpha never selects it. This generic oracle
/// has no render-mode or sample-mask input and therefore makes only the
/// explicit full-coverage fixture claim, not a geometric-coverage claim.
#[cfg(test)]
pub(crate) fn pack_device_pixels(
    candidate: &CandidateColorTarget,
    pixels: &[Rgba8],
) -> Result<DeviceColorBytes, TargetError> {
    let key = candidate.key();
    let format = key.format();
    let expected_pixels = key.extent().pixels() as usize;
    if pixels.len() != expected_pixels {
        return Err(TargetError::PixelCountMismatch {
            key,
            expected: expected_pixels,
            actual: pixels.len(),
        });
    }
    let byte_count = pixels
        .len()
        .checked_mul(format.bytes_per_pixel() as usize)
        .ok_or(TargetError::PixelBufferLengthOverflow {
            pixels: pixels.len(),
            bytes_per_pixel: format.bytes_per_pixel(),
        })?;
    let mut bytes = Vec::with_capacity(byte_count);
    match format {
        ColorTargetFormat::Index8 => bytes.extend(pixels.iter().map(|pixel| pixel.red)),
        ColorTargetFormat::Rgba16 => {
            for pixel in pixels {
                let packed = (u16::from(pixel.red >> 3) << 11)
                    | (u16::from(pixel.green >> 3) << 6)
                    | (u16::from(pixel.blue >> 3) << 1)
                    | 1;
                bytes.extend_from_slice(&packed.to_be_bytes());
            }
        }
        ColorTargetFormat::Rgba32 => {
            for pixel in pixels {
                bytes.extend_from_slice(&[pixel.red, pixel.green, pixel.blue, pixel.alpha]);
            }
        }
    }
    Ok(DeviceColorBytes {
        key,
        generation: candidate.generation(),
        format,
        bytes: Arc::new(bytes),
    })
}

#[cfg(test)]
pub(crate) fn unpack_device_pixels(
    format: ColorTargetFormat,
    bytes: &[u8],
) -> Result<Box<[Rgba8]>, TargetError> {
    let bytes_per_pixel = format.bytes_per_pixel() as usize;
    if !bytes.len().is_multiple_of(bytes_per_pixel) {
        return Err(TargetError::PixelByteLength {
            format,
            actual: bytes.len(),
            required_multiple: bytes_per_pixel,
        });
    }

    let mut pixels = Vec::with_capacity(bytes.len() / bytes_per_pixel);
    match format {
        ColorTargetFormat::Index8 => pixels.extend(bytes.iter().map(|&i| Rgba8::new(i, i, i, 255))),
        ColorTargetFormat::Rgba16 => {
            for bytes in bytes.chunks_exact(2) {
                let packed = u16::from_be_bytes([bytes[0], bytes[1]]);
                pixels.push(Rgba8 {
                    red: expand_five(((packed >> 11) & 0x1f) as u8),
                    green: expand_five(((packed >> 6) & 0x1f) as u8),
                    blue: expand_five(((packed >> 1) & 0x1f) as u8),
                    alpha: if packed & 1 == 0 { 0 } else { u8::MAX },
                });
            }
        }
        ColorTargetFormat::Rgba32 => {
            for bytes in bytes.chunks_exact(4) {
                pixels.push(Rgba8::new(bytes[0], bytes[1], bytes[2], bytes[3]));
            }
        }
    }
    Ok(pixels.into_boxed_slice())
}

#[cfg(test)]
const fn expand_five(value: u8) -> u8 {
    (value << 3) | (value >> 2)
}
