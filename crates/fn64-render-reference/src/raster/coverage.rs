use crate::gbi::*;
use super::*;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) struct CoverageResult {
    pub(super) pixel: Coverage,
    pub(super) memory: Coverage,
    pub(super) destination: Coverage,
    /// paraLLEl-RDP's `overflow`/`coverage_wrap` (`shaders/depth_test.h`):
    /// `pixel + memory > 8` in counts, with `memory` from
    /// [`memory_coverage`]. It gates `CLR_ON_CVG` (`shaders/blender.h`
    /// `blender`), AA blend enable, and the opaque and interpenetrating Z
    /// modes.
    pub(super) wraps: bool,
    pub(super) blend_enabled: bool,
}

/// The destination color/coverage the blender's memory inputs read.
///
/// Programming Manual Chapter 15, "Mode Bit Descriptions," defines `IM_RD`
/// as enabling the color/coverage read-modify-write access; it does not say
/// what the memory inputs hold when the bit is clear. paraLLEl-RDP (MIT)
/// `shaders/memory_interfacing.h` loads the destination pixel
/// unconditionally (`init_tile` -> `load_vram_color`) and
/// `decode_memory_color(image_read_en)` keeps its RGB either way, forcing
/// only memory coverage to `0xe0` (three-bit 7, count 8) when the read is
/// disabled. RT64 agrees on the color: its framebuffer selector is a
/// dual-source composite against the render target with no `IM_RD` gate
/// (`shared/rt64_blender.h` `runCycle`), and its `B_FRAMEBUFFER_ALPHA`
/// returns full coverage (`fromInputB`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) struct ReadFramebufferMemory {
    pub(super) rgba: [u8; 4],
    pub(super) coverage: Coverage,
}

impl ReadFramebufferMemory {
    pub(super) fn for_image_read(
        image_read: ImageRead,
        rgba: [u8; 4],
        stored_coverage: Coverage,
    ) -> Self {
        Self {
            rgba,
            coverage: memory_coverage(image_read, stored_coverage),
        }
    }
}

/// The memory coverage the RDP reads for one pixel: the stored count with
/// `IM_RD` set, full otherwise. paraLLEl-RDP's `decode_memory_color` forces
/// it to `0xe0` when the read is disabled, and `shaders/coverage.h`
/// `blend_coverage` notes "image_read_en to read memory coverage,
/// otherwise, it's 7". This is the only thing `IM_RD` changes; the blender's
/// `G_BL_A_MEM`, the coverage wrap, and `cvg_dst` all read this value.
pub(super) fn memory_coverage(image_read: ImageRead, stored: Coverage) -> Coverage {
    match image_read {
        ImageRead::Enabled => stored,
        ImageRead::Disabled => Coverage::FULL,
    }
}

/// Publicly specified routing between coverage wrap and the four Z modes.
///
/// Programming Manual Chapter 15, "Blender Modes and Assumptions," requires
/// wrapping interpenetrating fragments to take a coverage-adjustment path.
/// The manual does not publish that adjustment's arithmetic, so keeping the
/// unsupported outcome in this type prevents it from silently collapsing to
/// the ordinary opaque correlation test.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum DepthCoverageDecision {
    Pass,
    Reject,
    UnsupportedInterpenetratingCoverageAdjustment,
}

pub(super) fn depth_coverage_decision(
    mode: crate::gbi::DepthMode,
    relations: crate::depth::DepthRelations,
    coverage_wraps: bool,
    image_read: ImageRead,
) -> DepthCoverageDecision {
    use crate::gbi::DepthMode;

    // paraLLEl-RDP `shaders/depth_test.h`: interpenetrating takes the
    // coverage adjustment only when `front && farther && overflow`, and
    // otherwise follows the opaque rule. That narrowing is admitted only
    // with `IM_RD` clear; with it set every wrapping interpenetrating
    // fragment keeps the refusal it always had.
    if mode == DepthMode::Interpenetrating
        && coverage_wraps
        && (image_read == ImageRead::Enabled || (relations.in_front && relations.farther))
    {
        return DepthCoverageDecision::UnsupportedInterpenetratingCoverageAdjustment;
    }
    let passes =
        if matches!(mode, DepthMode::Opaque | DepthMode::Interpenetrating) && coverage_wraps {
            relations.in_front
        } else {
            crate::depth::mode_passes(mode, relations)
        };
    if passes {
        DepthCoverageDecision::Pass
    } else {
        DepthCoverageDecision::Reject
    }
}

/// `cvg_dst` accumulation per paraLLEl-RDP (`shaders/depth_test.h`,
/// `shaders/coverage.h` `blend_coverage`), with memory coverage from
/// [`memory_coverage`]: `wraps = pixel + memory > 8`, `blend_enabled =
/// force_blend || (antialias && !wraps)`, and Clamp/Wrap/Full/Save as
/// `min(sum, 8)` when blending else `pixel` / `sum` wrapped past 8 / full /
/// `memory`. With `IM_RD` clear every covered fragment wraps.
pub(super) fn coverage_result(
    pixel: Coverage,
    stored_memory: Coverage,
    other_mode: OtherMode,
) -> CoverageResult {
    let memory = memory_coverage(other_mode.image_read(), stored_memory);
    let sum = pixel.count() + memory.count();
    let wraps = sum > Coverage::FULL.count();
    let blend_enabled = other_mode.force_blend() || (other_mode.antialias_enabled() && !wraps);
    let destination = match other_mode.coverage_destination() {
        CoverageDestination::Clamp => {
            if blend_enabled {
                Coverage::new(sum.min(Coverage::FULL.count()))
            } else {
                pixel
            }
        }
        CoverageDestination::Wrap => Coverage::new(if wraps {
            sum - Coverage::FULL.count()
        } else {
            sum
        }),
        CoverageDestination::Full => Coverage::FULL,
        CoverageDestination::Save => memory,
    };
    CoverageResult {
        pixel,
        memory,
        destination,
        wraps,
        blend_enabled,
    }
}

pub(super) fn apply_coverage_alpha(
    other_mode: OtherMode,
    mut rgba: [u8; 4],
    coverage: Coverage,
) -> ([u8; 4], Coverage) {
    let coverage = if other_mode.coverage_times_alpha() {
        coverage.times_alpha(rgba[3])
    } else {
        coverage
    };
    if other_mode.alpha_coverage_select() {
        rgba[3] = coverage.alpha();
    }
    (rgba, coverage)
}

/// Selected sample offsets in eighth-pixel units. The public mask lies on a
/// 4×4 grid, so odd eighths express every sample center exactly.
pub(super) const COVERAGE_SAMPLES: [(i32, i32); 8] = [
    (1, 1),
    (5, 1),
    (3, 3),
    (7, 3),
    (1, 5),
    (5, 5),
    (3, 7),
    (7, 7),
];

/// Bounded host policy for choosing one on-primitive attribute point from a
/// partial coverage mask.
///
/// The public checkerboard positions and the requirement to correct partial
/// Z onto the primitive are known, but the silicon lookup is not. Keeping the
/// policy typed prevents a stable-order tie from masquerading as a discovered
/// centroid rule when hardware evidence eventually replaces it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum PartialAttributeSamplePolicy {
    NearestToPixelCenterStableOrder,
}

pub(super) const PARTIAL_ATTRIBUTE_SAMPLE_POLICY: PartialAttributeSamplePolicy =
    PartialAttributeSamplePolicy::NearestToPixelCenterStableOrder;

impl PartialAttributeSamplePolicy {
    fn select(self, mask: CoverageMask) -> CoveredAttributeSample {
        assert!(
            mask.0 != 0 && mask.0 != u8::MAX,
            "partial attribute selector requires coverage from one through seven samples"
        );
        match self {
            Self::NearestToPixelCenterStableOrder => {
                // Increasing squared distance from the pixel center, with
                // equal-distance samples retaining COVERAGE_SAMPLES order.
                // This total order is the bounded policy, not a silicon fact.
                const PREFERENCE: [usize; 8] = [2, 5, 1, 3, 4, 6, 0, 7];
                let sample_index = PREFERENCE
                    .into_iter()
                    .find(|&index| mask.0 & (1u8 << index) != 0)
                    .expect("nonzero partial coverage lost every checkerboard sample");
                let (x_eighth, y_eighth) = COVERAGE_SAMPLES[sample_index];
                CoveredAttributeSample {
                    sample_index: u8::try_from(sample_index)
                        .expect("eight-sample attribute index exceeds u8"),
                    x_eighth,
                    y_eighth,
                }
            }
        }
    }
}

/// Identity-preserving form of the public eight-sample coverage result.
///
/// Framebuffer storage keeps only the population count, but raster coverage
/// and future attribute correction need to know *which* sample positions were
/// covered. Every triangle/line evaluator returns this type and derives the
/// count only at the fragment boundary, preventing an early identity collapse.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CoverageMask(pub(super) u8);

impl CoverageMask {
    #[inline]
    pub(super) fn from_samples(mut covered: impl FnMut(i32, i32) -> bool) -> Self {
        let bits = COVERAGE_SAMPLES.iter().enumerate().fold(
            0u8,
            |bits, (index, &(offset_x, offset_y))| {
                if covered(offset_x, offset_y) {
                    bits | (1u8 << index)
                } else {
                    bits
                }
            },
        );
        Self(bits)
    }

    pub(super) fn coverage(self) -> Coverage {
        Coverage::new(self.0.count_ones() as u8)
    }

    /// Choose the point at which this fragment's attribute planes are
    /// evaluated.
    ///
    /// Programming Manual 15.4 requires partially covered Z samples to be
    /// corrected onto the primitive, but does not publish the RDP's covered-
    /// sample lookup. Full coverage therefore retains the ordinary pixel
    /// center. For partial coverage, the bounded reference chooses the
    /// covered checkerboard sample nearest that center, breaking equal-
    /// distance ties by the public sample-array order above. Keeping this as
    /// a typed policy prevents raw triangles, high-level triangles, and lines
    /// from silently choosing different correction points.
    pub(super) fn attribute_sample(self) -> AttributeSamplePoint {
        assert!(self.0 != 0, "zero coverage has no attribute sample");
        if self.0 == u8::MAX {
            return AttributeSamplePoint::PixelCenter;
        }

        AttributeSamplePoint::Covered(PARTIAL_ATTRIBUTE_SAMPLE_POLICY.select(self))
    }

    #[cfg(test)]
    pub(super) fn contains(self, sample_index: usize) -> bool {
        assert!(sample_index < COVERAGE_SAMPLES.len());
        self.0 & (1u8 << sample_index) != 0
    }
}

/// One coverage point proven to lie on a partially covered primitive.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) struct CoveredAttributeSample {
    pub(super) sample_index: u8,
    pub(super) x_eighth: i32,
    pub(super) y_eighth: i32,
}

/// Typed distinction between the uncorrected full-pixel center and a
/// coverage-derived on-primitive correction point.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum AttributeSamplePoint {
    PixelCenter,
    Covered(CoveredAttributeSample),
}

impl AttributeSamplePoint {
    pub(super) fn offsets_eighth(self) -> (i32, i32) {
        match self {
            Self::PixelCenter => (4, 4),
            Self::Covered(sample) => (sample.x_eighth, sample.y_eighth),
        }
    }
}

pub(super) const Q16_ONE: i64 = 1 << 16;

pub(super) fn fixed_mul_ratio(value: i32, numerator: i64, denominator: i64) -> i64 {
    i64::try_from((i128::from(value) * i128::from(numerator)).div_euclid(i128::from(denominator)))
        .expect("raw RDP fixed-point slope evaluation exceeds i64")
}

pub(super) fn ceil_ratio(numerator: i64, denominator: i64) -> i64 {
    -(-numerator).div_euclid(denominator)
}

pub(super) fn round_ratio(numerator: i128, denominator: i128) -> i128 {
    if numerator >= 0 {
        (numerator + denominator / 2).div_euclid(denominator)
    } else {
        -((-numerator + denominator / 2).div_euclid(denominator))
    }
}

pub(super) fn raw_attribute_plane(
    base: i32,
    dx: i32,
    de: i32,
    edge_delta_y_eighth: i32,
    edge_delta_x_q16: i64,
) -> i64 {
    let x_term = i64::try_from(
        (i128::from(dx) * i128::from(edge_delta_x_q16)).div_euclid(i128::from(Q16_ONE)),
    )
    .expect("raw RDP attribute d/dx evaluation exceeds i64");
    i64::from(base)
        .checked_add(fixed_mul_ratio(de, i64::from(edge_delta_y_eighth), 8))
        .and_then(|value| value.checked_add(x_term))
        .expect("raw RDP attribute plane evaluation exceeds i64")
}
