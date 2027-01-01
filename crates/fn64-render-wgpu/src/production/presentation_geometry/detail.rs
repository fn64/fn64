//! Map the host-resolution raster onto the delivered VI field.
//!
//! [`PresentationComposeMode::Direct`] bilinearly resamples the raster along
//! the exact VI scanout mapping; [`PresentationComposeMode::NativeMean`]
//! keeps each native pixel's mean and 3x3 material palette.

use super::PresentationComposeMode;
use crate::{ColorTargetFormat, ColorTargetKey};
#[cfg(test)]
use fn64_render::PresentationGeometry;
use fn64_render::{
    PresentationGeometryUnavailable, PresentedPostViField, ViAaMode, ViPixelType, ViScaleAxis,
    ViScanoutField,
};
#[cfg(test)]
use rayon::prelude::*;

#[derive(Clone, Copy)]
enum VerticalMapping {
    Axis(Axis, SourceLines),
    /// `osViRepeatLine`: every output row samples `source_y`.
    RepeatLine {
        count: u32,
        source_y: u32,
        scale: u32,
    },
    /// `osViFade`: every output row blends `source_y` and `next_y` with
    /// `weight` in 1/2048 steps.
    Fade {
        count: u32,
        source_y: u32,
        next_y: u32,
        scale: u32,
        weight: u32,
    },
}

impl VerticalMapping {
    fn taps(self) -> Vec<Tap> {
        match self {
            Self::Axis(axis, lines) => {
                let mut taps = axis.taps();
                for tap in &mut taps {
                    tap.lo = lines.physical(tap.lo, axis.scale as usize);
                    tap.hi = lines.physical(tap.hi, axis.scale as usize);
                }
                taps
            }
            Self::RepeatLine {
                count,
                source_y,
                scale,
            } => (0..count)
                .map(|i| {
                    let row = (source_y * scale + (i % scale)) as usize;
                    Tap {
                        lo: row,
                        hi: row,
                        weight: 0,
                    }
                })
                .collect(),
            Self::Fade {
                count,
                source_y,
                next_y,
                scale,
                weight,
            } => (0..count)
                .map(|i| {
                    let sub = i % scale;
                    Tap {
                        lo: (source_y * scale + sub) as usize,
                        hi: (next_y * scale + sub) as usize,
                        weight,
                    }
                })
                .collect(),
        }
    }

    fn samples(self) -> Option<Vec<usize>> {
        match self {
            Self::Axis(axis, lines) => Some(
                axis.samples()
                    .into_iter()
                    .map(|y| lines.physical(y, axis.scale as usize))
                    .collect(),
            ),
            Self::RepeatLine { .. } | Self::Fade { .. } => None,
        }
    }
}

/// VI_WIDTH counts pixels between field lines. The replay target keeps
/// physical rows, including the other field between consecutive lines.
#[derive(Clone, Copy)]
struct SourceLines {
    first: u32,
    step: u32,
    count: u32,
    output: u32,
    axis: ViScaleAxis,
}

impl SourceLines {
    fn physical(self, y: usize, scale: usize) -> usize {
        if self.step == 1 {
            return self.first as usize * scale + y;
        }
        (self.first as usize + (y / scale) * self.step as usize) * scale + y % scale
    }

    fn rows(self, range: std::ops::Range<u32>) -> std::iter::StepBy<std::ops::Range<u32>> {
        (self.first + range.start * self.step..self.first + range.end * self.step)
            .step_by(self.step as usize)
    }
}

pub(super) fn row_step(regs: fn64_render::ViScanoutRegisters, width: u32) -> Option<u32> {
    if regs.width() == width {
        Some(1)
    } else if regs.resample().field.interlaced() && width.checked_mul(2) == Some(regs.width()) {
        Some(2)
    } else {
        None
    }
}

pub(super) struct Mapping {
    x: Axis,
    y: VerticalMapping,
    origin: u32,
    bytes: usize,
    stride: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScanoutRejection {
    MissingRegisters,
    Blanked,
    UnsupportedScaleOrMode,
    PixelFormatMismatch,
    WidthMismatch,
    OriginOutOfBounds,
    NativeMeanFiltered,
    AxisOutOfBounds,
}

fn mapping(
    field: &PresentedPostViField,
    key: ColorTargetKey,
    scale: u32,
    mode: PresentationComposeMode,
) -> Result<Mapping, PresentationGeometryUnavailable> {
    check_support(field, key, scale, mode)
        .map_err(|_| PresentationGeometryUnavailable::UnsupportedScanout)
}

pub(super) fn check_support(
    field: &PresentedPostViField,
    key: ColorTargetKey,
    scale: u32,
    mode: PresentationComposeMode,
) -> Result<Mapping, ScanoutRejection> {
    let presentation = field.presentation();
    let regs = presentation
        .scanout
        .registers()
        .ok_or(ScanoutRejection::MissingRegisters)?;
    if presentation.blanked {
        return Err(ScanoutRejection::Blanked);
    }
    let filter = regs.filters();
    let axes = regs.resample();
    let extent = key.extent();
    let (width, height) = (field.width(), field.height());
    // `Direct` shows the multisampled raster, whose resolve stands in for the
    // VI's silhouette and divot filters; the shader applies gamma, and each
    // interlaced field's own origin and offset place its lines. `NativeMean`
    // compares the raster with the VI's own colors, so it needs a field those
    // filters left alone.
    let plain = filter.pixel_type == ViPixelType::Rgba16
        && filter.antialias_mode == ViAaMode::ResampleOnly
        && !filter.gamma
        && !filter.gamma_dither
        && !filter.divot
        && axes.field == ViScanoutField::Progressive
        && presentation.fade.is_none()
        && !presentation.repeat_line;
    if !mode.supports(scale) || width == 0 || height == 0 {
        return Err(ScanoutRejection::UnsupportedScaleOrMode);
    }
    if !matches!(
        (filter.pixel_type, key.format()),
        (ViPixelType::Rgba16, ColorTargetFormat::Rgba16)
            | (ViPixelType::Rgba32, ColorTargetFormat::Rgba32)
    ) {
        return Err(ScanoutRejection::PixelFormatMismatch);
    }
    if mode == PresentationComposeMode::NativeMean && !plain {
        return Err(ScanoutRejection::NativeMeanFiltered);
    }
    let step = row_step(regs, extent.width()).ok_or(ScanoutRejection::WidthMismatch)?;
    let stride = extent.width();
    let bytes_per_pixel = key.format().bytes_per_pixel();
    let bytes_offset = regs
        .origin()
        .checked_sub(key.address().get())
        .ok_or(ScanoutRejection::OriginOutOfBounds)?;
    if bytes_offset % bytes_per_pixel != 0 {
        return Err(ScanoutRejection::OriginOutOfBounds);
    }
    let pixel_offset = bytes_offset / bytes_per_pixel;
    let source_y = pixel_offset / stride;
    let source_x = pixel_offset % stride;
    if source_y >= extent.height() {
        return Err(ScanoutRejection::OriginOutOfBounds);
    }
    // Doubled-stride interlaced VI scanouts step by two target rows from
    // `source_y`; titles vary in whether even or odd fields begin on row
    // 0/1/2, so admit any valid `source_y < extent.height()` with `source_x == 0`.
    if step == 2 && source_x != 0 {
        return Err(ScanoutRejection::OriginOutOfBounds);
    }
    let lines = SourceLines {
        first: source_y,
        step,
        count: (extent.height() - source_y).div_ceil(step),
        output: height,
        axis: axes.y,
    };
    let geometry_width = stride
        .checked_mul(scale)
        .ok_or(ScanoutRejection::AxisOutOfBounds)?;
    let geometry_height = extent
        .height()
        .checked_mul(scale)
        .ok_or(ScanoutRejection::AxisOutOfBounds)?;
    let bytes = (geometry_width as usize)
        .checked_mul(geometry_height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or(ScanoutRejection::AxisOutOfBounds)?;
    let x = Axis::new(width, stride, source_x, scale, axes.x, mode)
        .ok_or(ScanoutRejection::AxisOutOfBounds)?;
    let y = if let Some(factor) = presentation.fade {
        let count = height
            .checked_mul(scale)
            .ok_or(ScanoutRejection::AxisOutOfBounds)?;
        if step == 2 && lines.count < 2 {
            return Err(ScanoutRejection::AxisOutOfBounds);
        }
        let next_y = (source_y + step).min(extent.height().saturating_sub(1));
        VerticalMapping::Fade {
            count,
            source_y,
            next_y,
            scale,
            weight: u32::from(factor.min(1024)) * 2,
        }
    } else if presentation.repeat_line {
        let count = height
            .checked_mul(scale)
            .ok_or(ScanoutRejection::AxisOutOfBounds)?;
        VerticalMapping::RepeatLine {
            count,
            source_y,
            scale,
        }
    } else {
        let axis = Axis::new(height, lines.count, 0, scale, axes.y, mode)
            .ok_or(ScanoutRejection::AxisOutOfBounds)?;
        if step == 2 && axis.replay_count != axis.count {
            return Err(ScanoutRejection::AxisOutOfBounds);
        }
        VerticalMapping::Axis(axis, lines)
    };
    Ok(Mapping {
        x,
        y,
        origin: regs.origin(),
        bytes,
        stride: geometry_width as usize,
    })
}

/// Conservative guest-pixel range that VI resampling and upscaled compose taps
/// touch along one axis.
fn axis_source_range(
    origin: u32,
    output: u32,
    extent: u32,
    axis: ViScaleAxis,
) -> std::ops::Range<u32> {
    let offset = u64::from(axis.offset_u2_10());
    let step = u64::from(axis.step_u2_10());
    // When downscaling (`step > 1024`), upscaled sub-samples spread by up to
    // +/-((scale - 1)/(2*scale)) * (step - 1024) around the native endpoints.
    // Bounding by half of `(step - 1024)` covers every scale >= 1 while
    // keeping exact 1:1 (`step <= 1024`, `offset & 0x3ff == 0`) tight.
    let half_spread = step.saturating_sub(1024).div_ceil(2);
    let first_offset = offset.saturating_sub(half_spread) >> ViScaleAxis::FRACTION_BITS;
    let last = (offset + u64::from(output.saturating_sub(1)) * step + half_spread)
        >> ViScaleAxis::FRACTION_BITS;
    let extra = if (offset & 0x3ff) != 0 || (step & 0x3ff) != 0 || half_spread != 0 {
        2
    } else {
        1
    };
    let start = (u64::from(origin) + first_offset).min(u64::from(extent)) as u32;
    let limit = (u64::from(origin) + last + extra).min(u64::from(extent)) as u32;
    start.min(limit)..limit
}

impl Mapping {
    pub(super) fn source_rows(&self) -> std::iter::StepBy<std::ops::Range<u32>> {
        match self.y {
            VerticalMapping::Axis(_, lines) => {
                lines.rows(axis_source_range(0, lines.output, lines.count, lines.axis))
            }
            VerticalMapping::Fade {
                source_y, next_y, ..
            } => (source_y..next_y + 1).step_by((next_y - source_y).max(1) as usize),
            VerticalMapping::RepeatLine { source_y, .. } => (source_y..source_y + 1).step_by(1),
        }
    }
}

/// The columns of `key` the VI samples for `field`, clamped to the target.
pub(super) fn source_cols(
    field: &PresentedPostViField,
    key: ColorTargetKey,
) -> std::ops::Range<u32> {
    let width = key.extent().width();
    let Some(regs) = field.presentation().scanout.registers() else {
        return 0..width;
    };
    let bpp = key.format().bytes_per_pixel();
    let pixel_offset = regs.origin().saturating_sub(key.address().get()) / bpp;
    let first = pixel_offset % width;
    axis_source_range(first, field.width(), width, regs.resample().x)
}

/// Map a guest-framebuffer dirty-pixel bitmask (1 bit per guest pixel in
/// `key`) onto a native-VI-pixel overlay bitmask (1 bit per native pixel in
/// `tables`), marking any native pixel whose compose taps touch a CPU-modified
/// guest pixel.
pub(super) fn build_native_overlay_mask(
    tables: &ComposeTables,
    scale: u32,
    guest_width: u32,
    guest_dirty_words: &[u32],
) -> Vec<u32> {
    let native_pixels = tables.native_width as usize * tables.native_height as usize;
    let mut mask = vec![0u32; native_pixels.div_ceil(32).max(1)];
    let is_guest_dirty = |gx: u32, gy: u32| -> bool {
        let idx = gy as usize * guest_width as usize + gx as usize;
        guest_dirty_words
            .get(idx >> 5)
            .is_some_and(|word| (word & (1u32 << (idx & 31))) != 0)
    };
    let s = scale as usize;
    let guest_x_range = |nx: usize| -> (u32, u32) {
        let ox = nx + tables.native_pad as usize;
        match tables.mode {
            PresentationComposeMode::NativeMean => {
                let mut lo = u32::MAX;
                let mut hi = 0u32;
                for dx in 0..s {
                    let gx = (tables.xs[ox * s + dx] / scale).saturating_sub(tables.guest_pad);
                    lo = lo.min(gx);
                    hi = hi.max(gx);
                }
                (lo, hi)
            }
            PresentationComposeMode::Direct => {
                let mut lo = u32::MAX;
                let mut hi = 0u32;
                for dx in 0..s {
                    let packed = tables.xs[2 * (ox * s + dx)];
                    let weight = tables.xs[2 * (ox * s + dx) + 1];
                    let x0 = ((packed & 0xffff) / scale).saturating_sub(tables.guest_pad);
                    lo = lo.min(x0);
                    hi = hi.max(x0);
                    if weight != 0 {
                        let x1 = ((packed >> 16) / scale).saturating_sub(tables.guest_pad);
                        lo = lo.min(x1);
                        hi = hi.max(x1);
                    }
                }
                (lo, hi)
            }
        }
    };
    let guest_y_range = |ny: usize| -> (u32, u32) {
        match tables.mode {
            PresentationComposeMode::NativeMean => {
                let mut lo = u32::MAX;
                let mut hi = 0u32;
                for dy in 0..s {
                    let gy = tables.ys[ny * s + dy] / scale;
                    lo = lo.min(gy);
                    hi = hi.max(gy);
                }
                (lo, hi)
            }
            PresentationComposeMode::Direct => {
                let mut lo = u32::MAX;
                let mut hi = 0u32;
                for dy in 0..s {
                    let packed = tables.ys[2 * (ny * s + dy)];
                    let weight = tables.ys[2 * (ny * s + dy) + 1];
                    let y0 = (packed & 0xffff) / scale;
                    lo = lo.min(y0);
                    hi = hi.max(y0);
                    if weight != 0 {
                        let y1 = (packed >> 16) / scale;
                        lo = lo.min(y1);
                        hi = hi.max(y1);
                    }
                }
                (lo, hi)
            }
        }
    };
    let x_ranges: Vec<(u32, u32)> = (0..tables.native_width as usize)
        .map(guest_x_range)
        .collect();
    for ny in 0..tables.native_height as usize {
        let (y_lo, y_hi) = guest_y_range(ny);
        let row_base = ny * tables.native_width as usize;
        for (nx, &(x_lo, x_hi)) in x_ranges.iter().enumerate() {
            'cell: for gy in y_lo..=y_hi {
                for gx in x_lo..=x_hi {
                    if is_guest_dirty(gx, gy) {
                        let idx = row_base + nx;
                        mask[idx >> 5] |= 1u32 << (idx & 31);
                        break 'cell;
                    }
                }
            }
        }
    }
    mask
}

/// The exact sampling inputs of one compose, narrowed for device upload.
///
/// `NativeMean` holds one nearest geometry index per output sample. `Direct`
/// holds two words per output sample: `lo | hi << 16`, then the weight of
/// `hi` in 1/2048 steps.
pub(crate) struct ComposeTables {
    pub mode: PresentationComposeMode,
    pub xs: Vec<u32>,
    pub ys: Vec<u32>,
    pub origin: u32,
    pub native_width: u32,
    pub native_height: u32,
    /// Output logical width (`native_width` in 4:3, or `native_width + 2 * native_pad`
    /// in widescreen Direct compose).
    pub output_width: u32,
    /// Symmetric horizontal widescreen wing columns per side in native-VI pixels (`0` in 4:3).
    pub native_pad: u32,
    /// Symmetric horizontal widescreen wing columns per side in guest pixels (`0` in 4:3).
    pub guest_pad: u32,
    /// The required geometry raster extent.
    pub geometry_width: u32,
    pub geometry_height: u32,
    /// The VI maps the field through its gamma curve.
    pub gamma: bool,
}

pub(super) fn tables(
    field: &PresentedPostViField,
    key: ColorTargetKey,
    scale: u32,
    mode: PresentationComposeMode,
) -> Result<ComposeTables, PresentationGeometryUnavailable> {
    use PresentationGeometryUnavailable::UnsupportedScanout;
    let map = mapping(field, key, scale, mode)?;
    let narrow = |samples: Vec<usize>| {
        samples
            .into_iter()
            .map(|sample| u32::try_from(sample).map_err(|_| UnsupportedScanout))
            .collect::<Result<Vec<_>, _>>()
    };
    let pack = |taps: Vec<Tap>| {
        let mut words = Vec::with_capacity(taps.len() * 2);
        for tap in taps {
            let lo = u16::try_from(tap.lo).map_err(|_| UnsupportedScanout)?;
            let hi = u16::try_from(tap.hi).map_err(|_| UnsupportedScanout)?;
            words.extend([u32::from(lo) | u32::from(hi) << 16, tap.weight]);
        }
        Ok(words)
    };
    let (xs, ys) = match mode {
        PresentationComposeMode::NativeMean => (
            narrow(map.x.samples())?,
            narrow(map.y.samples().ok_or(UnsupportedScanout)?)?,
        ),
        PresentationComposeMode::Direct => (pack(map.x.taps())?, pack(map.y.taps())?),
    };
    let geometry_width = u32::try_from(map.stride).map_err(|_| UnsupportedScanout)?;
    Ok(ComposeTables {
        mode,
        xs,
        ys,
        origin: map.origin,
        native_width: field.width(),
        native_height: field.height(),
        output_width: field.width(),
        native_pad: 0,
        guest_pad: 0,
        geometry_width,
        gamma: field.presentation().scanout.filters().gamma,
        geometry_height: u32::try_from(map.bytes / 4 / map.stride)
            .map_err(|_| UnsupportedScanout)?,
    })
}

/// Build Direct-compose scanout tables for a widened widescreen HLE 3D
/// geometry raster (`(guest_width + 2 * guest_pad) * scale` wide) mapped onto
/// an expanded `(native_width + 2 * native_pad) * scale` output image.
///
/// The horizontal tap generator continues the exact VI `step`/`offset` slope
/// seamlessly across both 4:3 seams into the left and right extended wings so
/// there is zero aspect distortion or boundary discontinuity.
pub(super) fn tables_widescreen(
    field: &PresentedPostViField,
    key: ColorTargetKey,
    scale: u32,
    aspect: crate::hle::widescreen::PresentationWidescreenMode,
) -> Result<ComposeTables, PresentationGeometryUnavailable> {
    use PresentationGeometryUnavailable::UnsupportedScanout;
    if !aspect.is_widened() {
        return tables(field, key, scale, PresentationComposeMode::Direct);
    }
    let map = mapping(field, key, scale, PresentationComposeMode::Direct)?;
    let (guest_pad, wide_guest_w) = aspect.expanded_width(key.extent().width());
    let (native_pad, output_width) = aspect.expanded_width(field.width());
    let wide_geom_w = wide_guest_w.checked_mul(scale).ok_or(UnsupportedScanout)?;
    let wide_geom_h = key
        .extent()
        .height()
        .checked_mul(scale)
        .ok_or(UnsupportedScanout)?;
    let out_samples_x = output_width.checked_mul(scale).ok_or(UnsupportedScanout)?;
    let s = i64::from(scale);
    let wide_limit = i64::from(wide_geom_w) - 1;
    let pad_geom_origin = map.x.origin + i64::from(guest_pad) * s;
    let pad_out = i64::from(native_pad) * s;

    let mut xs = Vec::with_capacity(out_samples_x as usize * 2);
    for i_wide in 0..out_samples_x {
        let i_rel = i64::from(i_wide) - pad_out;
        let position = 2 * s * map.x.offset + s * 1024 + (2 * i_rel + 1 - s) * map.x.step;
        let centered = position - 1024;
        let texel = centered.div_euclid(2048);
        let lo_i = (pad_geom_origin + texel).clamp(0, wide_limit);
        let hi_i = (pad_geom_origin + texel + 1).clamp(0, wide_limit);
        let lo = u16::try_from(lo_i).map_err(|_| UnsupportedScanout)?;
        let hi = u16::try_from(hi_i).map_err(|_| UnsupportedScanout)?;
        let weight = centered.rem_euclid(2048) as u32;
        xs.extend([u32::from(lo) | u32::from(hi) << 16, weight]);
    }

    let y_taps = map.y.taps();
    let mut ys = Vec::with_capacity(y_taps.len() * 2);
    for tap in y_taps {
        let lo = u16::try_from(tap.lo).map_err(|_| UnsupportedScanout)?;
        let hi = u16::try_from(tap.hi).map_err(|_| UnsupportedScanout)?;
        ys.extend([u32::from(lo) | u32::from(hi) << 16, tap.weight]);
    }

    Ok(ComposeTables {
        mode: PresentationComposeMode::Direct,
        xs,
        ys,
        origin: map.origin,
        native_width: field.width(),
        native_height: field.height(),
        output_width,
        native_pad,
        guest_pad,
        geometry_width: wide_geom_w,
        geometry_height: wide_geom_h,
        gamma: field.presentation().scanout.filters().gamma,
    })
}

/// CPU reference for `presentation_detail_compose.wgsl`.
#[cfg(test)]
pub(super) fn compose(
    field: &PresentedPostViField,
    key: ColorTargetKey,
    scale: u32,
    geometry_rgba8: &[u8],
) -> Result<PresentationGeometry, PresentationGeometryUnavailable> {
    use PresentationGeometryUnavailable::UnsupportedScanout;
    let map = mapping(field, key, scale, PresentationComposeMode::NativeMean)?;
    if map.bytes != geometry_rgba8.len() {
        return Err(UnsupportedScanout);
    }
    let x = map.x.samples();
    let y = map.y.samples().ok_or(UnsupportedScanout)?;
    let out = match scale {
        2 => raster::<2>(field.rgba8(), geometry_rgba8, map.stride, &x, &y),
        4 => raster::<4>(field.rgba8(), geometry_rgba8, map.stride, &x, &y),
        _ => unreachable!(),
    };
    PresentationGeometry::rgba8888(
        map.origin,
        scale,
        field.width() * scale,
        field.height() * scale,
        out,
    )
    .map_err(|_| UnsupportedScanout)
}

/// CPU reference for `presentation_direct_compose.wgsl`.
#[cfg(test)]
pub(super) fn compose_direct(
    field: &PresentedPostViField,
    key: ColorTargetKey,
    scale: u32,
    geometry_rgba8: &[u8],
) -> Result<PresentationGeometry, PresentationGeometryUnavailable> {
    use PresentationGeometryUnavailable::UnsupportedScanout;
    let map = mapping(field, key, scale, PresentationComposeMode::Direct)?;
    if map.bytes != geometry_rgba8.len() {
        return Err(UnsupportedScanout);
    }
    let out = direct_raster(
        field.rgba8(),
        field.width() as usize,
        scale as usize,
        geometry_rgba8,
        map.stride,
        &map.x.taps(),
        &map.y.taps(),
    );
    PresentationGeometry::rgba8888(
        map.origin,
        scale,
        field.width() * scale,
        field.height() * scale,
        out,
    )
    .map_err(|_| UnsupportedScanout)
}

// Outside a replayed target the native VI can still read RDRAM. Reserve a
// weight outside 0..2048 for that pixel in presentation_direct_compose.wgsl.
const NATIVE_TAP: u32 = u32::MAX;

/// Two geometry texels and the weight of `hi` in 1/2048 steps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Tap {
    lo: usize,
    hi: usize,
    weight: u32,
}

#[cfg(test)]
const TAP_ONE: u32 = 2048;

/// Each output channel is the integer bilinear blend of four geometry texels,
/// rounded half up. The weights multiply to at most 2^22, so every sum fits
/// a `u32` exactly as in the shader. Alpha is the native pixel's.
#[cfg(test)]
fn direct_raster(
    native: &[u8],
    native_width: usize,
    scale: usize,
    geometry: &[u8],
    stride: usize,
    xs: &[Tap],
    ys: &[Tap],
) -> Vec<u8> {
    let row_bytes = xs.len() * 4;
    let mut out = vec![0; row_bytes * ys.len()];
    out.par_chunks_mut(row_bytes)
        .zip(ys)
        .enumerate()
        .for_each(|(y, (out, ty))| {
            let native_row = (y / scale) * native_width;
            for (x, tx) in xs.iter().enumerate() {
                let texel = |gx: usize, gy: usize, c: usize| {
                    u32::from(geometry[(gy * stride + gx) * 4 + c])
                };
                let (wx, wy) = (tx.weight, ty.weight);
                if wx == NATIVE_TAP || wy == NATIVE_TAP {
                    let start = (native_row + x / scale) * 4;
                    out[x * 4..x * 4 + 4].copy_from_slice(&native[start..start + 4]);
                    continue;
                }
                for c in 0..3 {
                    let sum = texel(tx.lo, ty.lo, c) * (TAP_ONE - wx) * (TAP_ONE - wy)
                        + texel(tx.hi, ty.lo, c) * wx * (TAP_ONE - wy)
                        + texel(tx.lo, ty.hi, c) * (TAP_ONE - wx) * wy
                        + texel(tx.hi, ty.hi, c) * wx * wy;
                    out[x * 4 + c] = ((sum + (1 << 21)) >> 22) as u8;
                }
                out[x * 4 + 3] = native[(native_row + x / scale) * 4 + 3];
            }
        });
    out
}

#[derive(Clone, Copy)]
struct Axis {
    count: u32,
    replay_count: u32,
    origin: i64,
    scale: i64,
    limit: i64,
    offset: i64,
    step: i64,
}
impl Axis {
    fn new(
        output: u32,
        source: u32,
        origin: u32,
        scale: u32,
        axis: ViScaleAxis,
        mode: PresentationComposeMode,
    ) -> Option<Self> {
        let step = i64::from(axis.step_u2_10());
        let offset = i64::from(axis.offset_u2_10());
        if step == 0 || output == 0 || origin >= source {
            return None;
        }
        // VI integer positions name source pixel centers. A scaled guest pixel
        // has sample centers at (i + 1/2)/scale along each axis.
        let count = output.checked_mul(scale)?;
        let available = i64::from(source - origin);
        // Test the native VI center once for the whole scaled pixel. Subpixel
        // taps at an in-bounds center still hold the boundary as before.
        let remaining = available * 1024 - offset;
        if remaining <= 0 {
            return None;
        }
        let replay_pixels = ((remaining - 1) / step + 1).min(i64::from(output)) as u32;
        if replay_pixels < output && mode == PresentationComposeMode::NativeMean {
            return None;
        }
        let s = i64::from(scale);
        let limit = available * s - 1;
        let origin = i64::from(origin) * s;
        Some(Self {
            count,
            replay_count: replay_pixels * scale,
            origin,
            scale: s,
            limit,
            offset,
            step,
        })
    }
    /// The bilinear pair around each output sample's continuous geometry
    /// position. `samples` floors that position; texel centers sit half a
    /// texel later, so a 1:1 axis lands exactly on one texel with weight 0.
    fn taps(&self) -> Vec<Tap> {
        let Self {
            count,
            replay_count,
            origin,
            scale: s,
            limit,
            offset,
            step,
        } = *self;
        (0..count)
            .map(|i| {
                let position = 2 * s * offset + s * 1024 + (2 * i64::from(i) + 1 - s) * step;
                let centered = position - 1024;
                let texel = centered.div_euclid(2048);
                Tap {
                    lo: (origin + texel.clamp(0, limit)) as usize,
                    hi: (origin + (texel + 1).clamp(0, limit)) as usize,
                    weight: if i < replay_count {
                        centered.rem_euclid(2048) as u32
                    } else {
                        NATIVE_TAP
                    },
                }
            })
            .collect()
    }

    fn samples(&self) -> Vec<usize> {
        let Self {
            count,
            replay_count: _,
            origin,
            scale: s,
            limit,
            offset,
            step,
        } = *self;
        (0..count)
            .map(|i| {
                let position = 2 * s * offset + s * 1024 + (2 * i64::from(i) + 1 - s) * step;
                (origin + position.div_euclid(2048).clamp(0, limit)) as usize
            })
            .collect()
    }
}

#[cfg(test)]
fn axis_samples(
    output: u32,
    source: u32,
    origin: u32,
    scale: u32,
    axis: ViScaleAxis,
) -> Option<Vec<usize>> {
    Axis::new(
        output,
        source,
        origin,
        scale,
        axis,
        PresentationComposeMode::NativeMean,
    )
    .map(|a| a.samples())
}

// Two RGBA5551 code steps allow the GPU raster and native VI resampler
// to round the same material differently. Stronger disagreements keep the VI color.
#[cfg(test)]
const MATERIAL_TOLERANCE: u8 = 16;
// At a VI-filtered boundary even the closest native tap can already
// contain part of the other material.
#[cfg(test)]
const FILTERED_MATERIAL_TOLERANCE: u8 = 2 * MATERIAL_TOLERANCE;
#[cfg(test)]
const MIN_EDGE_CONTRAST: u8 = FILTERED_MATERIAL_TOLERANCE + 1;

#[cfg(test)]
#[inline]
fn rgb_distance(a: [u8; 4], b: [u8; 4]) -> u8 {
    a[0].abs_diff(b[0])
        .max(a[1].abs_diff(b[1]))
        .max(a[2].abs_diff(b[2]))
}

#[cfg(test)]
fn matches_material_mix(base: [u8; 4], left: [u8; 4], right: [u8; 4], axis: usize) -> bool {
    let span = i32::from(right[axis]) - i32::from(left[axis]);
    if span <= 0 {
        return false;
    }
    let t = (i32::from(base[axis]) - i32::from(left[axis])).clamp(0, span);
    (0..3).all(|c| {
        let interp = (span - t) * i32::from(left[c]) + t * i32::from(right[c]);
        (span * i32::from(base[c]) - interp).abs() <= span * i32::from(MATERIAL_TOLERANCE)
    })
}

/// A multisample resolve can leave the VI color only as a blend of two
/// distinct samples within the block.
#[cfg(test)]
fn on_sample_segment<const S: usize>(samples: &[[[u8; 4]; S]; S], base: [u8; 4]) -> bool {
    let flat: Vec<[u8; 4]> = samples.iter().flatten().copied().collect();
    flat.iter().enumerate().any(|(i, &a)| {
        flat[i + 1..].iter().any(|&b| {
            a[..3] != b[..3] && rgb_distance(base, segment_mix(base, a, b)) <= MATERIAL_TOLERANCE
        })
    })
}

/// The color on segment `a`..`b` nearest `pixel`, with `t` quantized to 1/256.
///
/// Each channel stays within `a[c]..=b[c]`. `a` and `b` must differ in RGB.
/// Every product fits `i32`: a squared RGB span is at most `3 * 255^2`.
#[cfg(test)]
fn segment_mix(pixel: [u8; 4], a: [u8; 4], b: [u8; 4]) -> [u8; 4] {
    let mut denom = 0;
    let mut dot = 0;
    for c in 0..3 {
        let edge = i32::from(b[c]) - i32::from(a[c]);
        denom += edge * edge;
        dot += (i32::from(pixel[c]) - i32::from(a[c])) * edge;
    }
    let t = (dot.clamp(0, denom) * 256 + denom / 2) / denom;
    let mut mix = a;
    for c in 0..3 {
        let edge = i32::from(b[c]) - i32::from(a[c]);
        mix[c] = (i32::from(a[c]) + ((edge * t + 128) >> 8)) as u8;
    }
    mix
}

/// Map each geometry sample to the nearest native neighbor color or blend of
/// two neighbors, so a multisampled silhouette keeps its partial coverage.
/// `palette` holds the distinct RGB colors of the native 3x3 neighborhood in
/// scan order; ties keep the earliest candidate in base, single, pair order.
#[cfg(test)]
fn material_samples<const S: usize>(
    samples: &[[[u8; 4]; S]; S],
    palette: &[[u8; 4]],
    base: [u8; 4],
) -> Option<[[[u8; 4]; S]; S]> {
    let mut mapped = *samples;
    for row in &mut mapped {
        for pixel in row {
            let mut best = base;
            let mut distance = rgb_distance(*pixel, base);
            for &candidate in palette {
                if distance == 0 {
                    break;
                }
                let d = rgb_distance(*pixel, candidate);
                if d < distance {
                    best = candidate;
                    distance = d;
                }
            }
            'pairs: for (i, &a) in palette.iter().enumerate() {
                for &b in &palette[i + 1..] {
                    if distance == 0 {
                        break 'pairs;
                    }
                    let mix = segment_mix(*pixel, a, b);
                    let d = rgb_distance(*pixel, mix);
                    if d < distance {
                        best = mix;
                        distance = d;
                    }
                }
            }
            if distance > FILTERED_MATERIAL_TOLERANCE {
                return None;
            }
            *pixel = [best[0], best[1], best[2], base[3]];
        }
    }
    Some(mapped)
}

#[cfg(test)]
fn raster<const S: usize>(
    native: &[u8],
    geometry: &[u8],
    stride: usize,
    xs: &[usize],
    ys: &[usize],
) -> Vec<u8> {
    let w = xs.len() / S;
    let h = ys.len() / S;
    let row_bytes = xs.len() * 4;
    let mut out = vec![0; row_bytes * ys.len()];
    out.par_chunks_mut(row_bytes * S)
        .enumerate()
        .for_each(|(y, out)| {
            let previous = y.saturating_sub(1) * w * 4;
            let current = y * w * 4;
            let next = (y + 1).min(h - 1) * w * 4;
            for x in 0..w {
                let pos = current + 4 * x;
                let base: [u8; 4] = native[pos..pos + 4].try_into().unwrap();
                let mut low = base;
                let mut high = base;
                let mut palette = [[0u8; 4]; 9];
                let mut used = 0;
                for row in [previous, current, next] {
                    for nx in x.saturating_sub(1)..=(x + 1).min(w - 1) {
                        let at = row + 4 * nx;
                        let color: [u8; 4] = native[at..at + 4].try_into().unwrap();
                        if !palette[..used].iter().any(|p| p[..3] == color[..3]) {
                            palette[used] = color;
                            used += 1;
                        }
                        for c in 0..3 {
                            low[c] = low[c].min(native[at + c]);
                            high[c] = high[c].max(native[at + c]);
                        }
                    }
                }
                let out_x = x * S * 4;
                if low[..3] == high[..3] {
                    for dy in 0..S {
                        for pix in out[dy * row_bytes + out_x..dy * row_bytes + out_x + 4 * S]
                            .chunks_exact_mut(4)
                        {
                            pix.copy_from_slice(&base);
                        }
                    }
                    continue;
                }
                let mut samples = [[[0u8; 4]; S]; S];
                let mut sum = [0i32; 3];
                let mut lo = [255u8; 3];
                let mut hi = [0u8; 3];
                for dy in 0..S {
                    let row = ys[y * S + dy] * stride;
                    for dx in 0..S {
                        let at = (row + xs[x * S + dx]) * 4;
                        let pixel: [u8; 4] = geometry[at..at + 4].try_into().unwrap();
                        samples[dy][dx] = pixel;
                        for c in 0..3 {
                            sum[c] += i32::from(pixel[c]);
                            lo[c] = lo[c].min(pixel[c]);
                            hi[c] = hi[c].max(pixel[c]);
                        }
                    }
                }
                if rgb_distance(high, low) >= MIN_EDGE_CONTRAST {
                    // The VI can blend the two materials at a silhouette into a
                    // color absent from every GPU sample. Match that color against
                    // their RGB segment to recover the edge's actual coverage.
                    let guide_agrees = samples
                        .iter()
                        .flatten()
                        .any(|&p| rgb_distance(p, base) <= MATERIAL_TOLERANCE)
                        || {
                            let axis = (0..3).max_by_key(|&c| high[c] - low[c]).unwrap();
                            let mut left = samples[0][0];
                            let mut right = left;
                            for ny in y.saturating_sub(1)..=(y + 1).min(h - 1) {
                                let row = ys[ny * S + S / 2] * stride;
                                for nx in x.saturating_sub(1)..=(x + 1).min(w - 1) {
                                    let at = (row + xs[nx * S + S / 2]) * 4;
                                    let p: [u8; 4] = geometry[at..at + 4].try_into().unwrap();
                                    if p[axis] < left[axis] {
                                        left = p;
                                    }
                                    if p[axis] > right[axis] {
                                        right = p;
                                    }
                                }
                            }
                            matches_material_mix(base, left, right, axis)
                        }
                        || on_sample_segment(&samples, base);
                    if guide_agrees {
                        if let Some(mapped) = material_samples(&samples, &palette[..used], base) {
                            for (dy, row) in mapped.iter().enumerate() {
                                let start = dy * row_bytes + out_x;
                                for (pix, color) in
                                    out[start..start + S * 4].chunks_exact_mut(4).zip(row)
                                {
                                    pix.copy_from_slice(color);
                                }
                            }
                            continue;
                        }
                    }
                }
                // Scale both signs together. This keeps the mean at the VI value
                // and prevents ringing beyond its native 3x3 color neighborhood.
                let count = (S * S) as i32;
                let mut gain = [256; 3];
                for c in 0..3 {
                    let below = sum[c] - i32::from(lo[c]) * count;
                    let above = i32::from(hi[c]) * count - sum[c];
                    let room_lo = i32::from(base[c] - low[c]) * count;
                    let room_hi = i32::from(high[c] - base[c]) * count;
                    if below > room_lo {
                        gain[c] = 256 * room_lo / below;
                    }
                    if above > room_hi {
                        gain[c] = gain[c].min(256 * room_hi / above);
                    }
                }
                for (dy, samples) in samples.iter().enumerate() {
                    let mut at = dy * row_bytes + out_x;
                    for sample in samples {
                        for c in 0..3 {
                            let value = (i32::from(sample[c]) * count - sum[c]) * gain[c];
                            let rounded = (value + count * 128).div_euclid(count * 256);
                            out[at + c] = (i32::from(base[c]) + rounded) as u8;
                        }
                        out[at + 3] = base[3];
                        at += 4;
                    }
                }
            }
        });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_render::{ViPresentation, ViScanoutRegisters, ViScanoutState};

    fn tap(lo: usize, hi: usize, weight: u32) -> Tap {
        Tap { lo, hi, weight }
    }

    #[test]
    fn direct_taps_are_exact_on_unit_axes_and_bilinear_on_vi_stretch() {
        let unit = ViScaleAxis::from_register(0x400);
        let taps = Axis::new(3, 4, 1, 2, unit, PresentationComposeMode::Direct)
            .unwrap()
            .taps();
        assert_eq!(
            taps.iter().map(|t| (t.lo, t.weight)).collect::<Vec<_>>(),
            [(2, 0), (3, 0), (4, 0), (5, 0), (6, 0), (7, 0)]
        );
        // WM2000's 480 -> 640 stretch: step 0.75 at 4x puts output sample i
        // at texel position 0.75 * i + 0.375.
        let vi_x = ViScaleAxis::from_register(0x300);
        let taps = Axis::new(2, 4, 0, 4, vi_x, PresentationComposeMode::Direct)
            .unwrap()
            .taps();
        assert_eq!(
            taps,
            [
                tap(0, 1, 768),
                tap(1, 2, 256),
                tap(1, 2, 1792),
                tap(2, 3, 1280),
                tap(3, 4, 768),
                tap(4, 5, 256),
                tap(4, 5, 1792),
                tap(5, 6, 1280),
            ]
        );
        // Step 1.5 with no offset reaches before the first texel; both taps clamp.
        let wide = ViScaleAxis::from_register(0x600);
        let first = Axis::new(2, 4, 0, 4, wide, PresentationComposeMode::Direct)
            .unwrap()
            .taps()[0];
        assert_eq!((first.lo, first.hi), (0, 0));
        // Every Direct density, including 8x, maps; NativeMean refuses 8x.
        for scale in [2, 4, 8] {
            assert!(PresentationComposeMode::Direct.supports(scale));
        }
        assert!(!PresentationComposeMode::NativeMean.supports(8));
    }

    #[test]
    fn direct_compose_copies_unit_axes_and_blends_stretched_axes() {
        let key = ColorTargetKey::try_new(
            fn64_render_ir::PhysicalMemoryLayout::try_new(8192)
                .unwrap()
                .address(4096)
                .unwrap(),
            crate::ColorTargetExtent::try_new(3, 2).unwrap(),
            ColorTargetFormat::Rgba16,
        )
        .unwrap();
        let native = field(0x13202, 4096 + 6);
        for scale in [2u32, 4, 8] {
            let stride = 3 * scale as usize;
            let rows = 2 * scale as usize;
            let geometry: Vec<u8> = (0..stride * rows)
                .flat_map(|i| [(i * 7) as u8, (i * 13) as u8, (i % stride * 9) as u8, 0])
                .collect();
            let image = compose_direct(&native, key, scale, &geometry).unwrap();
            assert_eq!(
                (image.width(), image.height(), image.origin()),
                (3 * scale, scale, 4102)
            );
            let out = image.rgba8();
            for y in 0..scale as usize {
                for x in 0..stride {
                    let at = 4 * (y * stride + x);
                    let source = 4 * ((scale as usize + y) * stride + x);
                    assert_eq!(
                        out[at..at + 3],
                        geometry[source..source + 3],
                        "{scale}x ({x}, {y})"
                    );
                    assert_eq!(out[at + 3], [255, 193, 255][x / scale as usize]);
                }
            }
            assert_eq!(
                compose_direct(&native, key, scale, &geometry[1..]),
                Err(PresentationGeometryUnavailable::UnsupportedScanout)
            );
            if scale == 8 {
                assert_eq!(
                    compose(&native, key, scale, &geometry),
                    Err(PresentationGeometryUnavailable::UnsupportedScanout),
                    "NativeMean refuses 8x explicitly"
                );
            }
        }
        // A half-texel weight averages two texels, rounding half up.
        let xs = [tap(0, 1, 1024)];
        let ys = [tap(0, 0, 0)];
        let geometry = [10, 0, 255, 9, 11, 255, 0, 9];
        let out = direct_raster(&[1, 2, 3, 77], 1, 1, &geometry, 2, &xs, &ys);
        assert_eq!(out, [11, 128, 128, 77]);
    }

    #[test]
    fn detail_axes_preserve_pixel_centers_origin_and_phase() {
        let axis = ViScaleAxis::from_register(0x400);
        assert_eq!(axis_samples(3, 4, 1, 2, axis).unwrap(), [2, 3, 4, 5, 6, 7]);
        let offset = ViScaleAxis::from_register(0x0200_0400);
        assert_eq!(axis_samples(2, 4, 1, 2, offset).unwrap(), [3, 4, 5, 6]);
        let vi_x = ViScaleAxis::from_register(0x300);
        assert_eq!(
            axis_samples(2, 4, 0, 4, vi_x).unwrap(),
            [0, 1, 2, 3, 3, 4, 5, 6]
        );
        assert!(axis_samples(4, 4, 1, 4, axis).is_none());
    }

    fn field(status: u32, origin: u32) -> PresentedPostViField {
        let mut words = [0; 14];
        words[0] = status;
        words[1] = origin;
        words[2] = 3;
        words[9] = (12 << 16) | 15;
        words[10] = (20 << 16) | 22;
        words[12] = 1024;
        words[13] = 1024;
        let presentation = ViPresentation {
            blanked: false,
            fade: None,
            repeat_line: false,
            noise_seed: 0,
            scanout: ViScanoutState::Registers(ViScanoutRegisters::from_words(words)),
        };
        PresentedPostViField::rgba8888(
            presentation,
            3,
            1,
            vec![50, 50, 50, 255, 100, 50, 100, 193, 130, 50, 170, 255],
        )
        .unwrap()
    }

    #[test]
    fn detail_resolves_diagonal_material_boundary_at_both_densities() {
        fn verify<const S: usize>() {
            let width = 3;
            let n = width * S;
            let pixel = |lit| {
                if lit {
                    [225, 194, 161, 255]
                } else {
                    [24, 32, 41, 255]
                }
            };
            let native: Vec<_> = (0..width * width)
                .flat_map(|i| pixel(i % width >= i / width))
                .collect();
            let expected: Vec<_> = (0..n * n).flat_map(|i| pixel(i % n >= i / n)).collect();
            let axis: Vec<_> = (0..n).collect();
            let out = raster::<S>(&native, &expected, n, &axis, &axis);
            assert_eq!(out, expected);
            let mut softened = native;
            for i in 0..width {
                let at = 4 * (i * width + i);
                softened[at..at + 4].copy_from_slice(&[124, 113, 101, 255]);
            }
            assert_eq!(raster::<S>(&softened, &expected, n, &axis, &axis), expected);
        }
        verify::<2>();
        verify::<4>();
    }

    fn blend(a: [u8; 4], b: [u8; 4], covered: u32, of: u32) -> [u8; 4] {
        let mix = |x: u8, y: u8| {
            ((u32::from(x) * (of - covered) + u32::from(y) * covered + of / 2) / of) as u8
        };
        [mix(a[0], b[0]), mix(a[1], b[1]), mix(a[2], b[2]), 0]
    }

    /// A multisample resolve leaves a partially covered sample between two
    /// materials. The compose keeps that coverage instead of snapping it.
    #[test]
    fn detail_keeps_partial_coverage_of_a_multisampled_edge() {
        const DARK: [u8; 4] = [24, 32, 41, 255];
        const LIT: [u8; 4] = [225, 194, 161, 255];
        const S: usize = 4;
        let native: Vec<u8> = (0..9)
            .flat_map(|i| if i % 3 == 0 { DARK } else { LIT })
            .collect();
        let n = 3 * S;
        let half = blend(DARK, LIT, 1, 2);
        let geometry: Vec<u8> = (0..n * n)
            .flat_map(|i| match i % n {
                x if x < S => DARK,
                x if x == S => half,
                _ => LIT,
            })
            .collect();
        let axis: Vec<_> = (0..n).collect();
        let out = raster::<S>(&native, &geometry, n, &axis, &axis);
        for y in 0..n {
            let at = 4 * (y * n + S);
            let pixel: [u8; 4] = out[at..at + 4].try_into().unwrap();
            assert!(rgb_distance(pixel, half) <= 1, "row {y}: {pixel:?}");
            assert!(rgb_distance(pixel, DARK) > FILTERED_MATERIAL_TOLERANCE);
            assert!(rgb_distance(pixel, LIT) > FILTERED_MATERIAL_TOLERANCE);
            assert_eq!(pixel[3], 255);
            let next: [u8; 4] = out[at + 4..at + 8].try_into().unwrap();
            assert_eq!(next, LIT);
        }
    }

    /// The VI color is a blend of two samples inside the block while every
    /// neighbor center the axis guide reads shows only one material.
    #[test]
    fn detail_guide_accepts_a_vi_blend_of_two_block_samples() {
        const A: [u8; 4] = [24, 32, 41, 255];
        const B: [u8; 4] = [225, 194, 161, 255];
        const S: usize = 4;
        let m = blend(A, B, 1, 2);
        let native: Vec<u8> = (0..9)
            .flat_map(|i| match i % 3 {
                0 => A,
                1 => [m[0], m[1], m[2], 255],
                _ => B,
            })
            .collect();
        let n = 3 * S;
        let geometry: Vec<u8> = (0..n * n)
            .flat_map(|i| if i % n == 2 * S - 1 { B } else { A })
            .collect();
        let axis: Vec<_> = (0..n).collect();
        let out = raster::<S>(&native, &geometry, n, &axis, &axis);
        for y in 0..n {
            for x in S..2 * S {
                let at = 4 * (y * n + x);
                let expected = if x == 2 * S - 1 { B } else { A };
                assert_eq!(out[at..at + 4], expected, "({x}, {y})");
            }
        }
    }

    /// Every output channel of an edge block lies within its native 3x3
    /// neighborhood's range, and its alpha is the native alpha.
    #[test]
    fn detail_blended_edges_stay_within_native_neighborhood() {
        const MATERIALS: [[u8; 4]; 4] = [
            [24, 32, 41, 200],
            [225, 194, 161, 200],
            [200, 40, 60, 200],
            [30, 180, 90, 200],
        ];
        fn verify<const S: usize>() {
            let (w, h) = (9, 7);
            let material = |x: usize, y: usize| MATERIALS[(x / 2 + y / 3 * 3 + x * y) % 4];
            let native: Vec<u8> = (0..w * h).flat_map(|i| material(i % w, i / w)).collect();
            let (gw, gh) = (w * S, h * S);
            let geometry: Vec<u8> = (0..gw * gh)
                .flat_map(|i| {
                    let (x, y) = (i % gw, i / gw);
                    let here = material(x / S, y / S);
                    let right = material((x / S + 1).min(w - 1), y / S);
                    let covered = ((x % S) * 4 + (y * 7 + x) % 3) as u32;
                    blend(here, right, covered.min(4 * S as u32), 4 * S as u32)
                })
                .collect();
            let xs: Vec<_> = (0..gw).collect();
            let ys: Vec<_> = (0..gh).collect();
            let out = raster::<S>(&native, &geometry, gw, &xs, &ys);
            let mut blended = 0;
            for y in 0..h {
                for x in 0..w {
                    let mut low = [255u8; 3];
                    let mut high = [0u8; 3];
                    for ny in y.saturating_sub(1)..=(y + 1).min(h - 1) {
                        for nx in x.saturating_sub(1)..=(x + 1).min(w - 1) {
                            let m = material(nx, ny);
                            for c in 0..3 {
                                low[c] = low[c].min(m[c]);
                                high[c] = high[c].max(m[c]);
                            }
                        }
                    }
                    for dy in 0..S {
                        for dx in 0..S {
                            let at = 4 * ((y * S + dy) * gw + x * S + dx);
                            let pixel = &out[at..at + 4];
                            for c in 0..3 {
                                assert!(
                                    (low[c]..=high[c]).contains(&pixel[c]),
                                    "{S}x block ({x}, {y}) sample ({dx}, {dy}): {pixel:?}"
                                );
                            }
                            assert_eq!(pixel[3], 200);
                            let p: [u8; 4] = pixel.try_into().unwrap();
                            if MATERIALS.iter().all(|&m| rgb_distance(p, m) != 0) {
                                blended += 1;
                            }
                        }
                    }
                }
            }
            assert!(blended > 0, "{S}x produced no blended edge sample");
        }
        verify::<2>();
        verify::<4>();
    }

    #[test]
    fn detail_flat_neighborhoods_copy_the_native_pixel() {
        fn verify<const S: usize>() {
            let (w, h) = (6, 5);
            let native: Vec<u8> = (0..w * h)
                .flat_map(|i| {
                    if i % w < 3 {
                        [90, 140, 200, 77]
                    } else {
                        [10, 20, 30, 99]
                    }
                })
                .collect();
            let (gw, gh) = (w * S, h * S);
            let geometry: Vec<u8> = (0..gw * gh * 4).map(|i| (i * 37 % 251) as u8).collect();
            let xs: Vec<_> = (0..gw).collect();
            let ys: Vec<_> = (0..gh).collect();
            let out = raster::<S>(&native, &geometry, gw, &xs, &ys);
            for y in 0..gh {
                for x in (0..S).chain(5 * S..6 * S) {
                    let at = 4 * (y * gw + x);
                    let expected = if x < S {
                        [90, 140, 200, 77]
                    } else {
                        [10, 20, 30, 99]
                    };
                    assert_eq!(out[at..at + 4], expected, "{S}x ({x}, {y})");
                }
            }
        }
        verify::<2>();
        verify::<4>();
    }

    #[test]
    fn detail_segment_mix_stays_between_its_endpoints() {
        let a = [0, 255, 17, 9];
        let b = [255, 0, 18, 1];
        assert_eq!(segment_mix(a, a, b), a);
        assert_eq!(segment_mix(b, a, b)[..3], b[..3]);
        assert_eq!(segment_mix([0, 0, 0, 0], a, b)[..3], [128, 128, 18]);
        assert_eq!(segment_mix([255, 255, 255, 0], a, b)[..3], [128, 128, 18]);
        for p in (0..=255u8).step_by(5) {
            let mix = segment_mix([p, p / 2, 255 - p, 0], a, b);
            for c in 0..3 {
                assert!((a[c].min(b[c])..=a[c].max(b[c])).contains(&mix[c]));
            }
        }
    }

    #[test]
    fn detail_uses_geometry_direction_and_keeps_material_color_within_native_neighbors() {
        let key = ColorTargetKey::try_new(
            fn64_render_ir::PhysicalMemoryLayout::try_new(8192)
                .unwrap()
                .address(4096)
                .unwrap(),
            crate::ColorTargetExtent::try_new(3, 2).unwrap(),
            ColorTargetFormat::Rgba16,
        )
        .unwrap();
        let field_at_row_one = field(0x13202, 4096 + 6);
        for scale in [2, 4] {
            let stride = 3 * scale as usize;
            let mut geometry = vec![255; stride * 2 * scale as usize * 4];
            for y in scale as usize..2 * scale as usize {
                for x in 0..stride {
                    let value = if x % (scale as usize) < scale as usize / 2 {
                        0
                    } else {
                        255
                    };
                    let i = (y * stride + x) * 4;
                    geometry[i..i + 4].copy_from_slice(&[value, 255 - value, 255 - value, 0]);
                }
            }
            let image = compose(&field_at_row_one, key, scale, &geometry).unwrap();
            assert_eq!(
                (image.width(), image.height(), image.origin()),
                (3 * scale, scale, 4102)
            );
            let pixels = image.rgba8();
            let mut sum = [0i32; 3];
            for y in 0..scale as usize {
                for x in 0..scale as usize {
                    let i = 4 * (y * stride + scale as usize + x);
                    let [r, g, b, a]: [u8; 4] = pixels[i..i + 4].try_into().unwrap();
                    assert!((50..=130).contains(&r) && (50..=170).contains(&b));
                    assert_eq!((g, a), (50, 193));
                    if x < scale as usize / 2 {
                        assert!(r < 100 && b > 100);
                    } else {
                        assert!(r > 100 && b < 100);
                    }
                    for (total, channel) in sum.iter_mut().zip([r, g, b]) {
                        *total += i32::from(channel);
                    }
                }
            }
            for (sum, base) in sum.into_iter().zip([100, 50, 100]) {
                assert!((sum - base * (scale * scale) as i32).abs() <= (scale * scale / 2) as i32);
            }
            assert_eq!(
                compose(&field(0x13202, 4098), key, scale, &geometry),
                Err(PresentationGeometryUnavailable::UnsupportedScanout)
            );
            assert_eq!(
                compose(&field(0x1320a, 4102), key, scale, &geometry),
                Err(PresentationGeometryUnavailable::UnsupportedScanout)
            );
            assert_eq!(
                compose(&field_at_row_one, key, scale, &geometry[1..]),
                Err(PresentationGeometryUnavailable::UnsupportedScanout)
            );
        }
    }

    #[test]
    fn doubled_stride_interlaced_scanout_preserves_physical_row_parity() {
        let key = ColorTargetKey::try_new(
            fn64_render_ir::PhysicalMemoryLayout::try_new(1 << 20)
                .unwrap()
                .address(4096)
                .unwrap(),
            crate::ColorTargetExtent::try_new(640, 480).unwrap(),
            ColorTargetFormat::Rgba16,
        )
        .unwrap();
        let scan = |status, parity, stride, offset| {
            let mut words = [0; 14];
            words[0] = status;
            words[1] = 4096 + offset;
            words[2] = stride;
            words[4] = parity;
            words[9] = 640;
            words[10] = 474;
            words[12] = 1024;
            words[13] = 1024;
            PresentedPostViField::rgba8888(
                ViPresentation {
                    scanout: ViScanoutState::Registers(ViScanoutRegisters::from_words(words)),
                    ..Default::default()
                },
                640,
                237,
                vec![255; 640 * 237 * 4],
            )
            .unwrap()
        };
        let mut pixels = vec![0; 1280 * 960 * 4];
        for (row, line) in pixels.chunks_exact_mut(1280 * 4).enumerate() {
            line.fill(row as u8);
        }
        // Both interlaced field-parity conventions (even->1/odd->2 AND
        // even->2/odd->1 AND even->0/odd->1) must map their exact physical rows.
        for (parity, first) in [(0, 1), (1, 2), (0, 2), (1, 1), (0, 0)] {
            let native = scan(0x42, parity, 1280, 1280 * first);
            let map = check_support(&native, key, 2, PresentationComposeMode::Direct).unwrap();
            assert!(map.source_rows().eq((0..237).map(|y| first + 2 * y)));
            let published = vec![0; 640 * 480 * 2];
            let mut storage = vec![0; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
            let other_parity = (first + 1) % 2;
            for row in (other_parity..480).step_by(2) {
                let offset = 4096 + row as usize * 1280;
                storage[offset..offset + 1280].fill(1);
            }
            let verify = |bytes: &[u8]| {
                super::super::classify_physical_framebuffer_match(
                    key,
                    map.source_rows(),
                    0..640,
                    &published,
                    &fn64_runtime::PhysicalRdramRead::from_storage(bytes),
                )
            };
            assert!(matches!(
                verify(&storage),
                super::super::FramebufferMatch::Exact
            ));
            storage[4096 + first as usize * 1280 + 3] = 1;
            let super::super::FramebufferMatch::PartialCpuOverlay { dirty_words } =
                verify(&storage)
            else {
                panic!("sampled write missing")
            };
            let tables = tables(&native, key, 2, PresentationComposeMode::Direct).unwrap();
            let mask = build_native_overlay_mask(&tables, 2, 640, &dirty_words);
            assert_eq!(mask[0], 1);
            assert!(mask[1..].iter().all(|&word| word == 0));
            let output = compose_direct(&native, key, 2, &pixels).unwrap();
            for (y, line) in output.rgba8().chunks_exact(1280 * 4).enumerate() {
                let row = first as usize * 2 + (y / 2) * 4 + y % 2;
                assert!(line.chunks_exact(4).all(|p| p[..3] == [row as u8; 3]));
            }
        }
        for other in [
            scan(0x43, 0, 1280, 1280),
            scan(2, 0, 1280, 1280),
            scan(0x42, 0, 1280, 1282),
            scan(0x42, 0, 1920, 1280),
            scan(0x42, 0, 1280, 1280 * 9),
        ] {
            assert!(check_support(&other, key, 2, PresentationComposeMode::Direct).is_err());
        }
    }

    #[test]
    fn direct_compose_supports_subrect_horizontal_origin_repeat_line_and_fade() {
        let key = ColorTargetKey::try_new(
            fn64_render_ir::PhysicalMemoryLayout::try_new(8192)
                .unwrap()
                .address(4096)
                .unwrap(),
            crate::ColorTargetExtent::try_new(6, 4).unwrap(),
            ColorTargetFormat::Rgba16,
        )
        .unwrap();
        // Subrect scanout starting at (source_x=2, source_y=1) with output 3x2.
        let mut words = [0u32; 14];
        words[0] = 0x13202;
        words[1] = 4096 + (6 + 2) * 2;
        words[2] = 6;
        words[9] = (12 << 16) | 15;
        words[10] = (20 << 16) | 24;
        words[12] = 1024;
        words[13] = 1024;
        let subrect = PresentedPostViField::rgba8888(
            ViPresentation {
                blanked: false,
                fade: None,
                repeat_line: false,
                noise_seed: 1,
                scanout: ViScanoutState::Registers(ViScanoutRegisters::from_words(words)),
            },
            3,
            2,
            vec![255; 3 * 2 * 4],
        )
        .unwrap();
        assert!(
            check_support(&subrect, key, 2, PresentationComposeMode::Direct)
                .unwrap()
                .source_rows()
                .eq(1..3)
        );
        assert_eq!(source_cols(&subrect, key), 2..5);
        for scale in [2u32, 4] {
            let t = tables(&subrect, key, scale, PresentationComposeMode::Direct).unwrap();
            assert_eq!(t.xs[0] & 0xffff, 2 * scale);
            assert_eq!(t.ys[0] & 0xffff, scale);
        }

        // Repeat-line scanout repeats source_y in Direct mode, refuses NativeMean.
        let mut repeat_pres = subrect.presentation();
        repeat_pres.repeat_line = true;
        let repeat_field =
            PresentedPostViField::rgba8888(repeat_pres, 3, 2, vec![255; 3 * 2 * 4]).unwrap();
        assert!(
            check_support(&repeat_field, key, 2, PresentationComposeMode::Direct)
                .unwrap()
                .source_rows()
                .eq(1..2)
        );
        let t = tables(&repeat_field, key, 2, PresentationComposeMode::Direct).unwrap();
        assert_eq!(t.ys.len(), 2 * 2 * 2);
        assert_eq!(t.ys[0] & 0xffff, 2);
        assert_eq!(t.ys[2] & 0xffff, 3);
        assert_eq!(t.ys[4] & 0xffff, 2);
        assert_eq!(t.ys[6] & 0xffff, 3);
        assert_eq!(
            tables(&repeat_field, key, 2, PresentationComposeMode::NativeMean).err(),
            Some(PresentationGeometryUnavailable::UnsupportedScanout)
        );

        // Fade scanout blends source_y and source_y + 1 in Direct mode.
        let mut fade_pres = subrect.presentation();
        fade_pres.fade = Some(512);
        let fade_field =
            PresentedPostViField::rgba8888(fade_pres, 3, 2, vec![255; 3 * 2 * 4]).unwrap();
        assert!(
            check_support(&fade_field, key, 2, PresentationComposeMode::Direct)
                .unwrap()
                .source_rows()
                .eq(1..3)
        );
        let t = tables(&fade_field, key, 2, PresentationComposeMode::Direct).unwrap();
        assert_eq!(t.ys[0] & 0xffff, 2);
        assert_eq!(t.ys[0] >> 16, 4);
        assert_eq!(t.ys[1], 1024);
    }

    #[test]
    fn direct_scanout_only_replays_pixels_whose_vi_center_is_in_bounds() {
        for origin in [0u32, 2, 3, 4] {
            for offset in [0u32, 1, 1023, 1024, 1536, 4095] {
                for step in [0u32, 1, 512, 1024, 2048, 4095] {
                    let axis = ViScaleAxis::from_register((offset << 16) | step);
                    let inside = |i: u32| step != 0 && origin * 1024 + offset + i * step < 4 * 1024;
                    for scale in [2, 4] {
                        let direct =
                            Axis::new(6, 4, origin, scale, axis, PresentationComposeMode::Direct);
                        let mean = Axis::new(
                            6,
                            4,
                            origin,
                            scale,
                            axis,
                            PresentationComposeMode::NativeMean,
                        );
                        assert_eq!(mean.is_some(), inside(5));
                        assert_eq!(direct.is_some(), inside(0));
                        if let Some(mapped) = direct {
                            for (i, tap) in mapped.taps().iter().enumerate() {
                                assert_eq!(tap.weight != NATIVE_TAP, inside(i as u32 / scale));
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn axis_source_range_covers_all_taps_for_downscaling_steps() {
        for origin in [0u32, 3] {
            for offset in [0u32, 256, 512, 1024, 1536] {
                for step in [512u32, 1024, 1536, 2048, 3072, 4095] {
                    let axis = ViScaleAxis::from_register((offset << 16) | step);
                    let output = 12u32;
                    let extent = 64u32;
                    let range = axis_source_range(origin, output, extent, axis);
                    for scale in [2u32, 4, 8] {
                        let Some(mapped) = Axis::new(
                            output,
                            extent,
                            origin,
                            scale,
                            axis,
                            PresentationComposeMode::Direct,
                        ) else {
                            continue;
                        };
                        for tap in mapped.taps() {
                            let lo = tap.lo as u32 / scale;
                            assert!(
                                range.contains(&lo),
                                "origin={origin} offset={offset} step={step} scale={scale}: lo={lo} outside {range:?}"
                            );
                            if tap.weight != 0 {
                                let hi = tap.hi as u32 / scale;
                                assert!(
                                    range.contains(&hi),
                                    "origin={origin} offset={offset} step={step} scale={scale}: hi={hi} outside {range:?}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}
