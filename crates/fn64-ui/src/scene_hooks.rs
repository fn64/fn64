//! Declarative per-title draw-distance, LOD threshold, and fog plane hook
//! contracts and [`SettingDecl`] builders.
//!
//! Every scene hook declares its execution boundary via [`SceneHookScope`]:
//! - [`SceneHookScope::GuestSimulation`] -> [`SettingScope::Simulation`]:
//!   mutates guest projection/cull/LOD/fog state in RDRAM or display lists, so
//!   it automatically folds into [`crate::simulation_settings_digest`].
//! - [`SceneHookScope::PresentationUniform`] -> [`SettingScope::Presentation`]:
//!   overrides host renderer uniforms without touching guest RDRAM, so it leaves
//!   [`crate::simulation_settings_digest`] unchanged.

use crate::settings::{SettingDecl, SettingDefault, SettingKind, SettingScope, SettingValue};

/// Setting key for a title's draw-distance scale override (`FloatRange`).
pub const DRAW_DISTANCE_SETTING_KEY: &str = "draw-distance";
/// Setting key for a title's LOD switch threshold scale override (`FloatRange`).
pub const LOD_DISTANCE_SETTING_KEY: &str = "lod-distance";
/// Setting key for a title's N64 fog start plane (`IntRange`, `0..=999`).
pub const FOG_START_SETTING_KEY: &str = "fog-start";
/// Setting key for a title's N64 fog end plane (`IntRange`, `1..=1000`).
pub const FOG_END_SETTING_KEY: &str = "fog-end";

pub const DRAW_DISTANCE_MIN_SCALE: f32 = 1.0;
pub const DRAW_DISTANCE_MAX_SCALE: f32 = 4.0;
pub const LOD_DISTANCE_MIN_SCALE: f32 = 1.0;
pub const LOD_DISTANCE_MAX_SCALE: f32 = 8.0;

/// Public libultra `gSPFogPosition` minimum coordinate (`0`).
pub const N64_FOG_PLANE_MIN: i32 = 0;
/// Public libultra `gSPFogPosition` maximum coordinate (`1000`).
pub const N64_FOG_PLANE_MAX: i32 = 1000;

/// Execution boundary of a per-title draw-distance, LOD, or fog hook.
///
/// Maps mechanically to [`SettingScope`] so guest-mutating hooks cannot be
/// misclassified as presentation-only and presentation fog-uniform overrides
/// cannot pollute the lockstep simulation policy digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SceneHookScope {
    /// Mutates guest geometry, projection far-clip, cull radius, LOD switch
    /// thresholds (`gSPBranchLessZ*`), or guest `gSPFogPosition` commands.
    /// Always classified as [`SettingScope::Simulation`].
    GuestSimulation,
    /// Overrides host presentation uniforms (e.g. renderer-side fog planes)
    /// without writing guest RDRAM or altering guest draw submission.
    /// Always classified as [`SettingScope::Presentation`].
    PresentationUniform,
}

impl SceneHookScope {
    pub const fn setting_scope(self) -> SettingScope {
        match self {
            Self::GuestSimulation => SettingScope::Simulation,
            Self::PresentationUniform => SettingScope::Presentation,
        }
    }
}

/// Loud validation errors for typed scene-hook parameter values.
#[derive(Debug, Clone, PartialEq)]
pub enum SceneHookError {
    NonFiniteValue {
        field: &'static str,
    },
    OutOfRangeFloat {
        field: &'static str,
        value: f32,
        min: f32,
        max: f32,
    },
    FogPlaneOutOfRange {
        field: &'static str,
        value: i32,
        min: i32,
        max: i32,
    },
    InvertedFogPlanes {
        start: i32,
        end: i32,
    },
    WrongSettingValueType {
        key: &'static str,
        expected: &'static str,
    },
}

impl std::fmt::Display for SceneHookError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NonFiniteValue { field } => write!(f, "{field} must be a finite number"),
            Self::OutOfRangeFloat {
                field,
                value,
                min,
                max,
            } => write!(f, "{field} ({value}) outside valid range {min}..={max}"),
            Self::FogPlaneOutOfRange {
                field,
                value,
                min,
                max,
            } => write!(
                f,
                "fog plane `{field}` ({value}) outside N64 gSPFogPosition range {min}..={max}"
            ),
            Self::InvertedFogPlanes { start, end } => write!(
                f,
                "fog start plane ({start}) must be strictly less than fog end plane ({end})"
            ),
            Self::WrongSettingValueType { key, expected } => {
                write!(f, "scene setting `{key}` expected {expected}")
            }
        }
    }
}

impl std::error::Error for SceneHookError {}

/// Typed draw-distance far-plane / cull-radius scale multiplier (`1.0..=4.0`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DrawDistanceOverride {
    far_plane_scale: f32,
}

impl Default for DrawDistanceOverride {
    fn default() -> Self {
        Self::NATIVE
    }
}

impl DrawDistanceOverride {
    pub const NATIVE: Self = Self {
        far_plane_scale: 1.0,
    };

    pub fn try_new(far_plane_scale: f32) -> Result<Self, SceneHookError> {
        if !far_plane_scale.is_finite() {
            return Err(SceneHookError::NonFiniteValue {
                field: "far_plane_scale",
            });
        }
        if !(DRAW_DISTANCE_MIN_SCALE..=DRAW_DISTANCE_MAX_SCALE).contains(&far_plane_scale) {
            return Err(SceneHookError::OutOfRangeFloat {
                field: "far_plane_scale",
                value: far_plane_scale,
                min: DRAW_DISTANCE_MIN_SCALE,
                max: DRAW_DISTANCE_MAX_SCALE,
            });
        }
        Ok(Self { far_plane_scale })
    }

    pub fn from_setting_value(value: &SettingValue) -> Result<Self, SceneHookError> {
        match value {
            SettingValue::Float(v) => Self::try_new(*v),
            _ => Err(SceneHookError::WrongSettingValueType {
                key: DRAW_DISTANCE_SETTING_KEY,
                expected: "float",
            }),
        }
    }

    pub const fn far_plane_scale(self) -> f32 {
        self.far_plane_scale
    }

    pub fn to_setting_value(self) -> SettingValue {
        SettingValue::Float(self.far_plane_scale)
    }

    /// Scale a positive native far-clip plane or cull distance.
    pub fn scale_far_plane(self, native_far: f32) -> f32 {
        assert!(
            native_far.is_finite() && native_far > 0.0,
            "native_far must be finite and > 0 (got {native_far:?})"
        );
        native_far * self.far_plane_scale
    }
}

/// Typed LOD switch-threshold scale multiplier (`1.0..=8.0`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LodThresholdOverride {
    distance_scale: f32,
}

impl Default for LodThresholdOverride {
    fn default() -> Self {
        Self::NATIVE
    }
}

impl LodThresholdOverride {
    pub const NATIVE: Self = Self {
        distance_scale: 1.0,
    };

    pub fn try_new(distance_scale: f32) -> Result<Self, SceneHookError> {
        if !distance_scale.is_finite() {
            return Err(SceneHookError::NonFiniteValue {
                field: "distance_scale",
            });
        }
        if !(LOD_DISTANCE_MIN_SCALE..=LOD_DISTANCE_MAX_SCALE).contains(&distance_scale) {
            return Err(SceneHookError::OutOfRangeFloat {
                field: "distance_scale",
                value: distance_scale,
                min: LOD_DISTANCE_MIN_SCALE,
                max: LOD_DISTANCE_MAX_SCALE,
            });
        }
        Ok(Self { distance_scale })
    }

    pub fn from_setting_value(value: &SettingValue) -> Result<Self, SceneHookError> {
        match value {
            SettingValue::Float(v) => Self::try_new(*v),
            _ => Err(SceneHookError::WrongSettingValueType {
                key: LOD_DISTANCE_SETTING_KEY,
                expected: "float",
            }),
        }
    }

    pub const fn distance_scale(self) -> f32 {
        self.distance_scale
    }

    pub fn to_setting_value(self) -> SettingValue {
        SettingValue::Float(self.distance_scale)
    }

    /// Scale a floating-point world-space LOD switch distance threshold.
    pub fn scale_threshold(self, native_threshold: f32) -> f32 {
        assert!(
            native_threshold.is_finite() && native_threshold >= 0.0,
            "native_threshold must be finite and >= 0 (got {native_threshold:?})"
        );
        native_threshold * self.distance_scale
    }

    /// Scale an integer N64 `gSPBranchLessZ` / `gSPBranchLessZraw` threshold
    /// with saturating arithmetic so pushing LOD distances back never wraps.
    pub fn scale_z_raw(self, native_z_raw: u32) -> u32 {
        let scaled = (f64::from(native_z_raw) * f64::from(self.distance_scale)).round();
        if scaled >= f64::from(u32::MAX) {
            u32::MAX
        } else {
            scaled as u32
        }
    }
}

/// Validated N64 fog start/end planes in public libultra `gSPFogPosition`
/// coordinates (`0 <= start < end <= 1000`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FogPlanes {
    start: i32,
    end: i32,
}

impl Default for FogPlanes {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl FogPlanes {
    /// Typical N64 default fog window (`min = 980, max = 1000`).
    pub const DEFAULT: Self = Self {
        start: 980,
        end: 1000,
    };

    pub fn try_new(start: i32, end: i32) -> Result<Self, SceneHookError> {
        if !(N64_FOG_PLANE_MIN..N64_FOG_PLANE_MAX).contains(&start) {
            return Err(SceneHookError::FogPlaneOutOfRange {
                field: "fog-start",
                value: start,
                min: N64_FOG_PLANE_MIN,
                max: N64_FOG_PLANE_MAX - 1,
            });
        }
        if !((N64_FOG_PLANE_MIN + 1)..=N64_FOG_PLANE_MAX).contains(&end) {
            return Err(SceneHookError::FogPlaneOutOfRange {
                field: "fog-end",
                value: end,
                min: N64_FOG_PLANE_MIN + 1,
                max: N64_FOG_PLANE_MAX,
            });
        }
        if start >= end {
            return Err(SceneHookError::InvertedFogPlanes { start, end });
        }
        Ok(Self { start, end })
    }

    pub const fn start(self) -> i32 {
        self.start
    }

    pub const fn end(self) -> i32 {
        self.end
    }

    /// Compute the signed 16-bit `(fm, fo)` fog multiplier and offset matching
    /// the public libultra `gSPFogPosition(gdl, min, max)` macro (`gbi.h`):
    /// `fm = 128000 / (max - min)` and `fo = (500 - min) * 256 / (max - min)`,
    /// truncated to low 16 bits (`_SHIFTL(fm, 16, 16) | _SHIFTL(fo, 0, 16)`).
    ///
    /// Note: on N64 hardware (and in `gbi.h`), spans with `end - start < 4`
    /// overflow signed 16-bit `fm` and wrap modulo 2^16. Call
    /// [`Self::checked_n64_fog_multiplier_offset`] when overflow should be
    /// rejected instead of matching hardware wraparound.
    pub const fn n64_fog_multiplier_offset(self) -> (i16, i16) {
        let span = self.end - self.start;
        let fm = 128_000 / span;
        let fo = (500 - self.start) * 256 / span;
        (fm as i16, fo as i16)
    }

    /// Checked variant of [`Self::n64_fog_multiplier_offset`] returning `None`
    /// when `fm` or `fo` exceeds signed 16-bit range (e.g., `end - start < 4`).
    pub const fn checked_n64_fog_multiplier_offset(self) -> Option<(i16, i16)> {
        let span = self.end - self.start;
        let fm = 128_000 / span;
        let fo = (500 - self.start) * 256 / span;
        if fm < i16::MIN as i32
            || fm > i16::MAX as i32
            || fo < i16::MIN as i32
            || fo > i16::MAX as i32
        {
            None
        } else {
            Some((fm as i16, fo as i16))
        }
    }
}

/// Build the declarative [`SettingDecl`] for a title's draw-distance hook,
/// mechanically inheriting `Simulation` vs `Presentation` from `scope`.
pub const fn draw_distance_setting_decl(scope: SceneHookScope) -> SettingDecl {
    let description = match scope {
        SceneHookScope::GuestSimulation => {
            "Extends guest draw distance / far clip plane (affects simulation)."
        }
        SceneHookScope::PresentationUniform => {
            "Extends host presentation far clip plane without altering guest state."
        }
    };
    SettingDecl {
        key: DRAW_DISTANCE_SETTING_KEY,
        label: "Draw distance",
        description,
        scope: scope.setting_scope(),
        requires_restart: false,
        kind: SettingKind::FloatRange {
            min: DRAW_DISTANCE_MIN_SCALE,
            max: DRAW_DISTANCE_MAX_SCALE,
            decimals: 2,
        },
        default: SettingDefault::Float(1.0),
    }
}

/// Build the declarative [`SettingDecl`] for a title's LOD threshold hook,
/// mechanically inheriting `Simulation` vs `Presentation` from `scope`.
pub const fn lod_distance_setting_decl(scope: SceneHookScope) -> SettingDecl {
    let description = match scope {
        SceneHookScope::GuestSimulation => {
            "Pushes back guest model LOD switch thresholds (affects simulation)."
        }
        SceneHookScope::PresentationUniform => {
            "Pushes back presentation-only LOD thresholds without altering guest state."
        }
    };
    SettingDecl {
        key: LOD_DISTANCE_SETTING_KEY,
        label: "LOD distance",
        description,
        scope: scope.setting_scope(),
        requires_restart: false,
        kind: SettingKind::FloatRange {
            min: LOD_DISTANCE_MIN_SCALE,
            max: LOD_DISTANCE_MAX_SCALE,
            decimals: 2,
        },
        default: SettingDefault::Float(1.0),
    }
}

/// Build the declarative [`SettingDecl`] for a title's fog start plane
/// (`0..=999` in libultra `gSPFogPosition` coordinates).
pub const fn fog_start_setting_decl(scope: SceneHookScope, default_start: i64) -> SettingDecl {
    let description = match scope {
        SceneHookScope::GuestSimulation => {
            "Overrides guest fog start plane in N64 gSPFogPosition units (affects simulation)."
        }
        SceneHookScope::PresentationUniform => {
            "Overrides host presentation fog start plane without altering guest state."
        }
    };
    SettingDecl {
        key: FOG_START_SETTING_KEY,
        label: "Fog start plane",
        description,
        scope: scope.setting_scope(),
        requires_restart: false,
        kind: SettingKind::IntRange {
            min: N64_FOG_PLANE_MIN as i64,
            max: (N64_FOG_PLANE_MAX - 1) as i64,
            suffix: "",
        },
        default: SettingDefault::Int(default_start),
    }
}

/// Build the declarative [`SettingDecl`] for a title's fog end plane
/// (`1..=1000` in libultra `gSPFogPosition` coordinates).
pub const fn fog_end_setting_decl(scope: SceneHookScope, default_end: i64) -> SettingDecl {
    let description = match scope {
        SceneHookScope::GuestSimulation => {
            "Overrides guest fog end plane in N64 gSPFogPosition units (affects simulation)."
        }
        SceneHookScope::PresentationUniform => {
            "Overrides host presentation fog end plane without altering guest state."
        }
    };
    SettingDecl {
        key: FOG_END_SETTING_KEY,
        label: "Fog end plane",
        description,
        scope: scope.setting_scope(),
        requires_restart: false,
        kind: SettingKind::IntRange {
            min: (N64_FOG_PLANE_MIN + 1) as i64,
            max: N64_FOG_PLANE_MAX as i64,
            suffix: "",
        },
        default: SettingDefault::Int(default_end),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{simulation_settings_digest, SettingStore};

    #[test]
    fn simulation_draw_distance_lod_and_fog_fold_into_policy_digest_while_presentation_does_not() {
        const DECLS: &[SettingDecl] = &[
            draw_distance_setting_decl(SceneHookScope::GuestSimulation),
            lod_distance_setting_decl(SceneHookScope::GuestSimulation),
            fog_start_setting_decl(SceneHookScope::PresentationUniform, 960),
            fog_end_setting_decl(SceneHookScope::PresentationUniform, 1000),
        ];

        let baseline_store = SettingStore::new();
        let baseline = simulation_settings_digest(DECLS, &baseline_store);

        // Changing Presentation fog planes leaves digest identical.
        let mut pres = baseline_store.clone();
        pres.set(&DECLS[2], SettingValue::Int(800)).unwrap();
        pres.set(&DECLS[3], SettingValue::Int(990)).unwrap();
        assert_eq!(simulation_settings_digest(DECLS, &pres), baseline);

        // Changing Simulation draw-distance folds into policy digest.
        let mut sim_draw = baseline_store.clone();
        sim_draw.set(&DECLS[0], SettingValue::Float(2.5)).unwrap();
        let d_draw = simulation_settings_digest(DECLS, &sim_draw);
        assert_ne!(d_draw, baseline);

        // Changing Simulation LOD distance folds into policy digest distinctly.
        let mut sim_lod = baseline_store.clone();
        sim_lod.set(&DECLS[1], SettingValue::Float(4.0)).unwrap();
        let d_lod = simulation_settings_digest(DECLS, &sim_lod);
        assert_ne!(d_lod, baseline);
        assert_ne!(d_lod, d_draw);

        // Simulation-scoped fog planes also fold into policy digest.
        const SIM_FOG_DECLS: &[SettingDecl] = &[
            fog_start_setting_decl(SceneHookScope::GuestSimulation, 960),
            fog_end_setting_decl(SceneHookScope::GuestSimulation, 1000),
        ];
        let fog_base = simulation_settings_digest(SIM_FOG_DECLS, &SettingStore::new());
        let mut fog_changed = SettingStore::new();
        fog_changed
            .set(&SIM_FOG_DECLS[0], SettingValue::Int(900))
            .unwrap();
        assert_ne!(
            simulation_settings_digest(SIM_FOG_DECLS, &fog_changed),
            fog_base
        );
    }

    #[test]
    fn fog_planes_validate_bounds_and_match_libultra_formula() {
        let std_fog = FogPlanes::try_new(980, 1000).unwrap();
        assert_eq!(std_fog.n64_fog_multiplier_offset(), (6400, -6144));
        assert_eq!(
            std_fog.checked_n64_fog_multiplier_offset(),
            Some((6400, -6144))
        );

        let mid_fog = FogPlanes::try_new(500, 1000).unwrap();
        assert_eq!(mid_fog.n64_fog_multiplier_offset(), (256, 0));
        assert_eq!(mid_fog.checked_n64_fog_multiplier_offset(), Some((256, 0)));

        // Extreme narrow span (999, 1000) matches gbi.h 16-bit `_SHIFTL` wrap
        // (`128000 as i16 == -3072`, `-499 * 256 as i16 == 3328`) while the
        // checked variant reports overflow via `None`.
        let narrow = FogPlanes::try_new(999, 1000).unwrap();
        assert_eq!(narrow.n64_fog_multiplier_offset(), (-3072, 3328));
        assert_eq!(narrow.checked_n64_fog_multiplier_offset(), None);

        assert!(matches!(
            FogPlanes::try_new(950, 950),
            Err(SceneHookError::InvertedFogPlanes {
                start: 950,
                end: 950
            })
        ));
        assert!(matches!(
            FogPlanes::try_new(980, 900),
            Err(SceneHookError::InvertedFogPlanes {
                start: 980,
                end: 900
            })
        ));
        assert!(matches!(
            FogPlanes::try_new(-1, 1000),
            Err(SceneHookError::FogPlaneOutOfRange {
                field: "fog-start",
                ..
            })
        ));
        assert!(matches!(
            FogPlanes::try_new(0, 1001),
            Err(SceneHookError::FogPlaneOutOfRange {
                field: "fog-end",
                ..
            })
        ));
    }

    #[test]
    fn draw_distance_and_lod_overrides_reject_invalid_values_and_saturate_z() {
        assert!(matches!(
            DrawDistanceOverride::try_new(f32::NAN),
            Err(SceneHookError::NonFiniteValue { .. })
        ));
        assert!(matches!(
            DrawDistanceOverride::try_new(0.5),
            Err(SceneHookError::OutOfRangeFloat { .. })
        ));
        let dd = DrawDistanceOverride::try_new(2.0).unwrap();
        assert_eq!(dd.scale_far_plane(1000.0), 2000.0);

        assert!(matches!(
            LodThresholdOverride::try_new(9.0),
            Err(SceneHookError::OutOfRangeFloat { .. })
        ));
        let lod = LodThresholdOverride::try_new(4.0).unwrap();
        assert_eq!(lod.scale_threshold(250.0), 1000.0);
        assert_eq!(lod.scale_z_raw(1000), 4000);
        assert_eq!(lod.scale_z_raw(u32::MAX / 2), u32::MAX);
    }
}
