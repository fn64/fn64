use super::*;

/// The census's sustained rank-1 program and its complete CI4/RGBA16
/// sampling identity. Admission is deliberately literal: changing any one
/// field routes the draw through [`sample_point`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RankOneCi4Rgba16;

fn rank_one_ci4_rgba16_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        crate::diag_env::diag_env("FN64_TEXRECT_RANK_ONE_SPECIALIZATION")
            .is_none_or(|value| value != "0")
    })
}

#[cfg(test)]
thread_local! {
    static FORCE_GENERIC_RANK_ONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn with_generic_rank_one_for_test<R>(run: impl FnOnce() -> R) -> R {
    FORCE_GENERIC_RANK_ONE.with(|forced| {
        struct Reset<'a> {
            forced: &'a std::cell::Cell<bool>,
            previous: bool,
        }
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.forced.set(self.previous);
            }
        }
        let previous = forced.replace(true);
        let _reset = Reset { forced, previous };
        run()
    })
}

impl RankOneCi4Rgba16 {
    const COMBINE_LOW: u32 = 0xfcff_ffff;
    const COMBINE_HIGH: u32 = 0xfffd_f6fb;
    const OTHER_MODE_HIGH: u32 = 0x0000_acef;
    const OTHER_MODE_LOW: u32 = 0x0050_41c8;

    pub(super) fn admit(
        combine: CombineParams,
        other_mode: OtherMode,
        target_format: ColorTargetFormat,
        lut_mode: TextureLutMode,
        tile: TexrectTileBinding,
        draw: TexrectDraw,
    ) -> Option<Self> {
        #[cfg(test)]
        if FORCE_GENERIC_RANK_ONE.with(std::cell::Cell::get) {
            return None;
        }
        let descriptor = tile.descriptor();
        let size = tile.size();
        (rank_one_ci4_rgba16_enabled()
            && combine.low() == Self::COMBINE_LOW
            && combine.high() == Self::COMBINE_HIGH
            && other_mode.high() == Self::OTHER_MODE_HIGH
            && other_mode.low() == Self::OTHER_MODE_LOW
            && target_format == ColorTargetFormat::Rgba16
            && lut_mode == TextureLutMode::Rgba16
            && descriptor.format() == ImageFormat::ColorIndex
            && descriptor.size() == PixelSize::Bits4
            && descriptor.line_words() == 1
            && descriptor.tmem().get() == 0
            && descriptor.palette() == 0
            && !descriptor.s_mode().mirror()
            && !descriptor.s_mode().clamp()
            && descriptor.mask_s() == 4
            && descriptor.shift_s() == 0
            && !descriptor.t_mode().mirror()
            && !descriptor.t_mode().clamp()
            && descriptor.mask_t() == 4
            && descriptor.shift_t() == 0
            && size.low_s().raw() == 0
            && size.low_t().raw() == 0
            && size.high_s().raw() == 60
            && size.high_t().raw() == 60
            && !draw.flipped_axes)
            .then_some(Self)
    }

    pub(super) fn sample<S: crate::TmemByteSource + ?Sized>(
        self,
        tmem: &S,
        s: i16,
        t: i16,
    ) -> Result<[u8; 4], PointSampleError> {
        let column = (i64::from(s).div_euclid(32) & 15) as u16;
        let row = (i64::from(t).div_euclid(32) & 15) as u16;
        let linear = row * 8 + column / 2;
        let source_address = if row & 1 == 0 { linear } else { linear ^ 4 };
        let packed = tmem.valid_byte(source_address).ok_or_else(|| {
            fn64_diag::hit(fn64_diag::Kind::NeverWritten, "tmem.rank_one_texel");
            PointSampleError::from(PhysicalTexelReadError::InvalidTexelByte {
                address: source_address,
            })
        })?;
        let index = if column & 1 == 0 {
            packed >> 4
        } else {
            packed & 0x0f
        };
        let palette_address = 0x0800 + u16::from(index) * 8;
        let high = tmem.valid_byte(palette_address).ok_or_else(|| {
            fn64_diag::hit(fn64_diag::Kind::NeverWritten, "tmem.rank_one_palette");
            PointSampleError::from(PhysicalTexelReadError::InvalidTexelByte {
                address: palette_address,
            })
        })?;
        let low_address = palette_address + 1;
        let low = tmem.valid_byte(low_address).ok_or_else(|| {
            fn64_diag::hit(fn64_diag::Kind::NeverWritten, "tmem.rank_one_palette");
            PointSampleError::from(PhysicalTexelReadError::InvalidTexelByte {
                address: low_address,
            })
        })?;
        let packed = u16::from_be_bytes([high, low]);
        let expand = |five: u16| ((five << 3) | (five >> 2)) as u8;
        Ok([
            expand((packed >> 11) & 0x1f),
            expand((packed >> 6) & 0x1f),
            expand((packed >> 1) & 0x1f),
            if packed & 1 == 0 { 0 } else { 0xff },
        ])
    }
}

#[cfg(test)]
#[path = "tests/rank_one_ci4_rgba16.rs"]
mod rank_one_ci4_rgba16_tests;
