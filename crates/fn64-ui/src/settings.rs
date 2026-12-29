//! Declarative per-title settings schema and mechanical `Simulation` digest.
//!
//! Instead of letting title crates draw arbitrary egui widgets or override a
//! `fn simulation_flags_digest(&self) -> u64 { 0 }` default, every title
//! declares its settings as static data (`&'static [SettingDecl]`). `fn64-ui`
//! renders them generically and [`simulation_settings_digest`] computes the
//! handshake/replay digest mechanically over every [`SettingScope::Simulation`]
//! declaration.

use std::collections::{BTreeMap, BTreeSet};

use sha2::{Digest, Sha256};

/// Authority scope of a declared setting (whether it affects guest determinism).
///
/// Restart requirements are modeled independently via [`SettingDecl::requires_restart`]
/// so a boot-time ROM patch is both `Simulation` (folded into netplay handshake
/// digests) AND restart-required, whereas a host-only renderer option can be
/// `Presentation` + restart-required without falsifying the simulation digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingScope {
    /// Display or host-presentation only; excluded from simulation digest and
    /// free to toggle during lockstep netplay once cleared by the determinism gate.
    Presentation,
    /// Affects guest-visible state, registers, matrices, or ROM bytes;
    /// automatically folded into [`simulation_settings_digest`].
    Simulation,
}

/// Typed value domain for one [`SettingDecl`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SettingKind {
    Bool,
    Enum {
        /// `(serialized_key, display_label)` pairs.
        variants: &'static [(&'static str, &'static str)],
    },
    IntRange {
        min: i64,
        max: i64,
        suffix: &'static str,
    },
    FloatRange {
        min: f32,
        max: f32,
        decimals: usize,
    },
}

/// `const`-constructible default value paired with [`SettingKind`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SettingDefault {
    Bool(bool),
    Enum(&'static str),
    Int(i64),
    Float(f32),
}

impl SettingDefault {
    pub fn to_value(self) -> SettingValue {
        match self {
            Self::Bool(v) => SettingValue::Bool(v),
            Self::Enum(v) => SettingValue::Enum(v.to_owned()),
            Self::Int(v) => SettingValue::Int(v),
            Self::Float(v) => SettingValue::Float(canonical_f32(v)),
        }
    }
}

/// Runtime value of one declared setting.
#[derive(Debug, Clone, PartialEq)]
pub enum SettingValue {
    Bool(bool),
    Enum(String),
    Int(i64),
    Float(f32),
}

/// Static declaration of one title-owned setting.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SettingDecl {
    pub key: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub scope: SettingScope,
    /// Whether changing this setting requires relaunching the process before
    /// taking effect. Orthogonal to [`SettingScope`].
    pub requires_restart: bool,
    pub kind: SettingKind,
    pub default: SettingDefault,
}

/// Live entry handed to `fn64-ui` for generic rendering in the Settings panel.
#[derive(Debug, Clone, PartialEq)]
pub struct TitleSettingEntry<'a> {
    pub decl: &'a SettingDecl,
    pub value: SettingValue,
}

/// Loud validation failure when setting a declarative setting value.
#[derive(Debug, Clone, PartialEq)]
pub enum SettingValidationError {
    TypeMismatch {
        key: &'static str,
        expected: &'static str,
    },
    InvalidVariant {
        key: &'static str,
        value: String,
    },
    IntOutOfRange {
        key: &'static str,
        value: i64,
        min: i64,
        max: i64,
    },
    FloatOutOfRange {
        key: &'static str,
        value: f32,
        min: f32,
        max: f32,
    },
    NonFiniteFloat {
        key: &'static str,
    },
}

impl std::fmt::Display for SettingValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TypeMismatch { key, expected } => {
                write!(f, "setting `{key}` expects a {expected} value")
            }
            Self::InvalidVariant { key, value } => {
                write!(f, "setting `{key}` rejected unknown variant {value:?}")
            }
            Self::IntOutOfRange {
                key,
                value,
                min,
                max,
            } => write!(f, "setting `{key}` value {value} outside {min}..={max}"),
            Self::FloatOutOfRange {
                key,
                value,
                min,
                max,
            } => write!(f, "setting `{key}` value {value} outside {min}..={max}"),
            Self::NonFiniteFloat { key } => {
                write!(f, "setting `{key}` requires a finite float value")
            }
        }
    }
}

impl std::error::Error for SettingValidationError {}

fn canonical_f32(v: f32) -> f32 {
    if v == 0.0 {
        0.0
    } else {
        v
    }
}

impl SettingDecl {
    /// Validate that this declaration's own schema and default are well-formed.
    /// Panics loudly on broken declarations (inverted ranges, non-finite
    /// bounds, empty/duplicate enum variant ids, invalid default).
    pub fn validate_schema(&self) {
        assert!(!self.key.trim().is_empty(), "SettingDecl key must not be empty");
        assert!(
            !self.label.trim().is_empty(),
            "SettingDecl `{}` label must not be empty",
            self.key
        );
        match self.kind {
            SettingKind::Bool => {}
            SettingKind::Enum { variants } => {
                assert!(
                    !variants.is_empty(),
                    "SettingDecl `{}` enum must declare at least one variant",
                    self.key
                );
                let mut seen = BTreeSet::new();
                for &(id, label) in variants {
                    assert!(
                        !id.trim().is_empty(),
                        "SettingDecl `{}` contains an empty enum variant id",
                        self.key
                    );
                    assert!(
                        !label.trim().is_empty(),
                        "SettingDecl `{}` variant `{id}` has an empty label",
                        self.key
                    );
                    assert!(
                        seen.insert(id),
                        "SettingDecl `{}` contains duplicate enum variant id `{id}`",
                        self.key
                    );
                }
            }
            SettingKind::IntRange { min, max, .. } => {
                assert!(
                    min <= max,
                    "SettingDecl `{}` IntRange has min ({min}) > max ({max})",
                    self.key
                );
            }
            SettingKind::FloatRange { min, max, decimals } => {
                assert!(
                    min.is_finite() && max.is_finite(),
                    "SettingDecl `{}` FloatRange bounds must be finite (got {min}..={max})",
                    self.key
                );
                assert!(
                    min <= max,
                    "SettingDecl `{}` FloatRange has min ({min}) > max ({max})",
                    self.key
                );
                assert!(
                    decimals <= 6,
                    "SettingDecl `{}` FloatRange decimals ({decimals}) exceeds maximum 6",
                    self.key
                );
            }
        }
        self.validate(&self.default.to_value()).unwrap_or_else(|err| {
            panic!("SettingDecl `{}` default is invalid: {err}", self.key)
        });
    }

    /// Validate that `value` matches this declaration's type and domain.
    pub fn validate(&self, value: &SettingValue) -> Result<SettingValue, SettingValidationError> {
        match (self.kind, value) {
            (SettingKind::Bool, SettingValue::Bool(v)) => Ok(SettingValue::Bool(*v)),
            (SettingKind::Bool, _) => Err(SettingValidationError::TypeMismatch {
                key: self.key,
                expected: "bool",
            }),
            (SettingKind::Enum { variants }, SettingValue::Enum(v)) => {
                if variants.iter().any(|(id, _)| id == v) {
                    Ok(SettingValue::Enum(v.clone()))
                } else {
                    Err(SettingValidationError::InvalidVariant {
                        key: self.key,
                        value: v.clone(),
                    })
                }
            }
            (SettingKind::Enum { .. }, _) => Err(SettingValidationError::TypeMismatch {
                key: self.key,
                expected: "enum",
            }),
            (SettingKind::IntRange { min, max, .. }, SettingValue::Int(v)) => {
                if (*v >= min) && (*v <= max) {
                    Ok(SettingValue::Int(*v))
                } else {
                    Err(SettingValidationError::IntOutOfRange {
                        key: self.key,
                        value: *v,
                        min,
                        max,
                    })
                }
            }
            (SettingKind::IntRange { .. }, _) => Err(SettingValidationError::TypeMismatch {
                key: self.key,
                expected: "integer",
            }),
            (SettingKind::FloatRange { min, max, .. }, SettingValue::Float(v)) => {
                if !v.is_finite() {
                    return Err(SettingValidationError::NonFiniteFloat { key: self.key });
                }
                if *v >= min && *v <= max {
                    Ok(SettingValue::Float(canonical_f32(*v)))
                } else {
                    Err(SettingValidationError::FloatOutOfRange {
                        key: self.key,
                        value: *v,
                        min,
                        max,
                    })
                }
            }
            (SettingKind::FloatRange { .. }, _) => Err(SettingValidationError::TypeMismatch {
                key: self.key,
                expected: "float",
            }),
        }
    }
}

/// Host display choice. Only the shell resolves Auto against the room view.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String", into = "&'static str")]
pub enum SoloScreenCrop {
    #[default]
    Off,
    Auto,
    QuadP1,
    QuadP2,
    QuadP3,
    QuadP4,
    Split2pTop,
    Split2pBottom,
    Split2pLeft,
    Split2pRight,
}

impl SoloScreenCrop {
    pub const ALL: [Self; 10] = [
        Self::Off,
        Self::Auto,
        Self::QuadP1,
        Self::QuadP2,
        Self::QuadP3,
        Self::QuadP4,
        Self::Split2pTop,
        Self::Split2pBottom,
        Self::Split2pLeft,
        Self::Split2pRight,
    ];

    pub fn key(self) -> &'static str {
        CROP_VARIANTS[self as usize].0
    }

    pub fn label(self) -> &'static str {
        CROP_VARIANTS[self as usize].1
    }
}

impl From<SoloScreenCrop> for &'static str {
    fn from(value: SoloScreenCrop) -> Self {
        value.key()
    }
}

impl TryFrom<String> for SoloScreenCrop {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::ALL
            .into_iter()
            .find(|mode| mode.key() == value)
            .ok_or("expected off, auto, p1 through p4, or 2p-top/bottom/left/right")
    }
}

const CROP_VARIANTS: &[(&str, &str)] = &[
    ("off", "Off"),
    ("auto", "Auto (My Seat)"),
    ("p1", "P1 · top left"),
    ("p2", "P2 · top right"),
    ("p3", "P3 · bottom left"),
    ("p4", "P4 · bottom right"),
    ("2p-top", "2P · top"),
    ("2p-bottom", "2P · bottom"),
    ("2p-left", "2P · left"),
    ("2p-right", "2P · right"),
];

pub const SOLO_SCREEN_CROP_SETTING: SettingDecl = SettingDecl {
    key: "solo-screen-crop",
    label: "Solo screen",
    description: "Show only one split-screen view on this display.",
    scope: SettingScope::Presentation,
    requires_restart: false,
    kind: SettingKind::Enum {
        variants: CROP_VARIANTS,
    },
    default: SettingDefault::Enum("off"),
};

/// Canonical [`SettingDecl`] for the Presentation-only host display frame-rate
/// target (`Native`, `30 Hz`, `60 Hz`, `120 Hz`).
///
/// Unconditionally [`SettingScope::Presentation`] with `requires_restart: false`
/// so switching frame rate live mid-gameplay never mutates guest simulation or
/// [`simulation_settings_digest`].
pub const FRAME_RATE_TARGET_SETTING: SettingDecl = SettingDecl {
    key: "frame-rate",
    label: "Frame rate",
    description: "Host display pacing target (Native, 30 Hz, 60 Hz, 120 Hz). Presentation-only; guest logic and audio stay at 1.0x speed.",
    scope: SettingScope::Presentation,
    requires_restart: false,
    kind: SettingKind::Enum {
        variants: &[
            ("native", "Native"),
            ("30hz", "30 Hz"),
            ("60hz", "60 Hz"),
            ("120hz", "120 Hz"),
        ],
    },
    default: SettingDefault::Enum("native"),
};

/// Built-in declarative [`SettingDecl`] for opt-in guarded 3D motion
/// interpolation (`Off` or `Guarded3d`).
///
/// Strictly [`SettingScope::Presentation`]: excluded from
/// [`simulation_settings_digest`] so toggling smooth 3D motion never alters
/// netplay handshakes, save states, or simulation determinism.
pub const MOTION_INTERPOLATION_SETTING: SettingDecl = SettingDecl {
    key: "motion-interpolation",
    label: "Smooth 3D motion",
    description: crate::model::SMOOTH_3D_MOTION_DISCLOSURE,
    scope: SettingScope::Presentation,
    requires_restart: false,
    kind: SettingKind::Enum {
        variants: &[("off", "Off"), ("guarded-3d", "Guarded 3D")],
    },
    default: SettingDefault::Enum("off"),
};

/// Active value store for a title's declarative [`SettingDecl`] slice.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SettingStore {
    values: BTreeMap<String, SettingValue>,
}

impl SettingStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Validate and store `value` for `decl`.
    pub fn set(
        &mut self,
        decl: &SettingDecl,
        value: SettingValue,
    ) -> Result<(), SettingValidationError> {
        decl.validate_schema();
        let validated = decl.validate(&value)?;
        self.values.insert(decl.key.to_owned(), validated);
        Ok(())
    }

    /// Resolve the active value for `decl`, falling back to `decl.default`.
    pub fn effective(&self, decl: &SettingDecl) -> SettingValue {
        decl.validate_schema();
        match self.values.get(decl.key) {
            Some(v) => decl.validate(v).unwrap_or_else(|err| {
                panic!(
                    "SettingStore invariant violated for `{}`: {err}",
                    decl.key
                )
            }),
            None => decl
                .validate(&decl.default.to_value())
                .unwrap_or_else(|err| {
                    panic!(
                        "SettingDecl default for `{}` is invalid: {err}",
                        decl.key
                    )
                }),
        }
    }

    /// Build the ordered snapshot entries handed to `fn64-ui` for rendering.
    pub fn entries<'a>(&self, decls: &'a [SettingDecl]) -> Vec<TitleSettingEntry<'a>> {
        decls
            .iter()
            .map(|decl| TitleSettingEntry {
                decl,
                value: self.effective(decl),
            })
            .collect()
    }
}

/// Compute the deterministic SHA-256 digest of every
/// [`SettingScope::Simulation`]-scoped setting in `decls` (including
/// restart-required simulation settings).
///
/// Order-independent over `decls` (sorted by `decl.key`), rejects duplicate
/// keys and malformed schemas/defaults loudly, and ignores
/// [`SettingScope::Presentation`] entries completely.
pub fn simulation_settings_digest(decls: &[SettingDecl], store: &SettingStore) -> [u8; 32] {
    let mut seen_keys = BTreeSet::new();
    let mut sim_decls: Vec<&SettingDecl> = Vec::new();
    for decl in decls {
        decl.validate_schema();
        assert!(
            seen_keys.insert(decl.key),
            "duplicate SettingDecl key {:?}",
            decl.key
        );
        if decl.scope == SettingScope::Simulation {
            sim_decls.push(decl);
        }
    }
    sim_decls.sort_by_key(|decl| decl.key);

    let mut hasher = Sha256::new();
    hasher.update(b"fn64.simulation-settings.v1\0");
    hasher.update((sim_decls.len() as u64).to_le_bytes());

    for decl in sim_decls {
        let key_bytes = decl.key.as_bytes();
        hasher.update((key_bytes.len() as u64).to_le_bytes());
        hasher.update(key_bytes);

        match store.effective(decl) {
            SettingValue::Bool(v) => {
                hasher.update([0x01u8, u8::from(v)]);
            }
            SettingValue::Enum(s) => {
                hasher.update([0x02u8]);
                hasher.update((s.len() as u64).to_le_bytes());
                hasher.update(s.as_bytes());
            }
            SettingValue::Int(v) => {
                hasher.update([0x03u8]);
                hasher.update(v.to_le_bytes());
            }
            SettingValue::Float(v) => {
                assert!(v.is_finite(), "non-finite float in simulation setting `{}`", decl.key);
                hasher.update([0x04u8]);
                hasher.update(canonical_f32(v).to_bits().to_le_bytes());
            }
        }
    }

    hasher.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAMERA_VARIANTS: &[(&str, &str)] = &[
        ("original", "Original 4:3"),
        ("widescreen", "Widescreen 16:9"),
    ];

    const DECLS: &[SettingDecl] = &[
        SettingDecl {
            key: "camera",
            label: "Game camera",
            description: "Widens the guest match projection matrix.",
            scope: SettingScope::Simulation,
            requires_restart: false,
            kind: SettingKind::Enum {
                variants: CAMERA_VARIANTS,
            },
            default: SettingDefault::Enum("original"),
        },
        SettingDecl {
            key: "lod-bias",
            label: "LOD distance",
            description: "Pushes back guest model LOD thresholds.",
            scope: SettingScope::Simulation,
            requires_restart: false,
            kind: SettingKind::IntRange {
                min: 0,
                max: 4,
                suffix: "x",
            },
            default: SettingDefault::Int(1),
        },
        SettingDecl {
            key: "hd-textures",
            label: "HD texture pack",
            description: "Presentation-only texture override.",
            scope: SettingScope::Presentation,
            requires_restart: true,
            kind: SettingKind::Bool,
            default: SettingDefault::Bool(false),
        },
        SettingDecl {
            key: "rom-region-patch",
            label: "Boot patch",
            description: "Simulation-affecting boot patch; requires restart.",
            scope: SettingScope::Simulation,
            requires_restart: true,
            kind: SettingKind::FloatRange {
                min: 0.0,
                max: 2.0,
                decimals: 2,
            },
            default: SettingDefault::Float(1.0),
        },
    ];

    #[test]
    fn presentation_changes_do_not_alter_digest_while_restart_simulation_settings_do() {
        let baseline_store = SettingStore::new();
        let baseline = simulation_settings_digest(DECLS, &baseline_store);

        let mut pres_only = baseline_store.clone();
        pres_only
            .set(&DECLS[2], SettingValue::Bool(true))
            .expect("valid presentation bool");
        assert_eq!(simulation_settings_digest(DECLS, &pres_only), baseline);

        // Restart-required Simulation settings MUST affect the netplay digest.
        let mut boot_sim = baseline_store.clone();
        boot_sim
            .set(&DECLS[3], SettingValue::Float(1.5))
            .expect("valid restart-required simulation float");
        assert_ne!(simulation_settings_digest(DECLS, &boot_sim), baseline);
    }

    #[test]
    fn simulation_changes_alter_digest_and_order_of_decls_does_not() {
        let mut store = SettingStore::new();
        let d0 = simulation_settings_digest(DECLS, &store);

        let reversed: Vec<SettingDecl> = DECLS.iter().rev().copied().collect();
        assert_eq!(simulation_settings_digest(&reversed, &store), d0);

        store
            .set(&DECLS[0], SettingValue::Enum("widescreen".into()))
            .expect("valid enum");
        let d1 = simulation_settings_digest(DECLS, &store);
        assert_ne!(d1, d0);

        store
            .set(&DECLS[1], SettingValue::Int(3))
            .expect("valid int");
        let d2 = simulation_settings_digest(DECLS, &store);
        assert_ne!(d2, d1);
        assert_ne!(d2, d0);
    }

    #[test]
    fn invalid_values_are_rejected_loudly() {
        let mut store = SettingStore::new();
        assert!(matches!(
            store.set(&DECLS[0], SettingValue::Enum("ultrawide".into())),
            Err(SettingValidationError::InvalidVariant { key: "camera", .. })
        ));
        assert!(matches!(
            store.set(&DECLS[1], SettingValue::Int(99)),
            Err(SettingValidationError::IntOutOfRange { key: "lod-bias", .. })
        ));
        assert!(matches!(
            store.set(&DECLS[3], SettingValue::Float(f32::NAN)),
            Err(SettingValidationError::NonFiniteFloat { .. })
        ));
    }

    #[test]
    #[should_panic(expected = "duplicate SettingDecl key")]
    fn duplicate_setting_keys_panic_loudly() {
        let dup = [DECLS[0], DECLS[0]];
        let _ = simulation_settings_digest(&dup, &SettingStore::new());
    }

    #[test]
    #[should_panic(expected = "IntRange has min")]
    fn inverted_range_schema_panics_loudly() {
        let bad = SettingDecl {
            key: "bad-range",
            label: "Bad",
            description: "",
            scope: SettingScope::Presentation,
            requires_restart: false,
            kind: SettingKind::IntRange {
                min: 10,
                max: 2,
                suffix: "",
            },
            default: SettingDefault::Int(5),
        };
        bad.validate_schema();
    }

    #[test]
    #[should_panic(expected = "duplicate enum variant id")]
    fn duplicate_enum_variant_schema_panics_loudly() {
        const DUP_VARIANTS: &[(&str, &str)] = &[("a", "A"), ("a", "A2")];
        let bad = SettingDecl {
            key: "bad-enum",
            label: "Bad",
            description: "",
            scope: SettingScope::Presentation,
            requires_restart: false,
            kind: SettingKind::Enum {
                variants: DUP_VARIANTS,
            },
            default: SettingDefault::Enum("a"),
        };
        bad.validate_schema();
    }

    #[test]
    fn crop_is_live_and_excluded_from_simulation_digest() {
        let crop = SOLO_SCREEN_CROP_SETTING;
        crop.validate_schema();
        assert_eq!(crop.scope, SettingScope::Presentation);
        assert!(!crop.requires_restart);
        let decls = [DECLS[0], crop];
        let mut store = SettingStore::new();
        let baseline = simulation_settings_digest(&decls, &store);
        for mode in SoloScreenCrop::ALL {
            store
                .set(&crop, SettingValue::Enum(mode.key().into()))
                .unwrap();
            assert_eq!(simulation_settings_digest(&decls, &store), baseline);
        }
    }

    #[test]
    fn frame_rate_target_setting_is_presentation_only_and_never_affects_simulation_digest() {
        FRAME_RATE_TARGET_SETTING.validate_schema();
        assert_eq!(FRAME_RATE_TARGET_SETTING.scope, SettingScope::Presentation);
        assert!(!FRAME_RATE_TARGET_SETTING.requires_restart);

        let decls = [DECLS[0], FRAME_RATE_TARGET_SETTING];
        let mut store = SettingStore::new();
        let baseline = simulation_settings_digest(&decls, &store);
        for variant in ["native", "30hz", "60hz", "120hz"] {
            store
                .set(
                    &FRAME_RATE_TARGET_SETTING,
                    SettingValue::Enum(variant.to_owned()),
                )
                .unwrap();
            assert_eq!(
                simulation_settings_digest(&decls, &store),
                baseline,
                "changing Presentation-scoped frame-rate to {variant} must never perturb simulation digest"
            );
        }
        assert!(matches!(
            store.set(&FRAME_RATE_TARGET_SETTING, SettingValue::Enum("240hz".into())),
            Err(SettingValidationError::InvalidVariant { key: "frame-rate", .. })
        ));
    }

    #[test]
    fn motion_interpolation_setting_is_presentation_only_and_defaults_off() {
        MOTION_INTERPOLATION_SETTING.validate_schema();
        assert_eq!(MOTION_INTERPOLATION_SETTING.scope, SettingScope::Presentation);
        assert!(!MOTION_INTERPOLATION_SETTING.requires_restart);
        assert_eq!(
            MOTION_INTERPOLATION_SETTING.default,
            SettingDefault::Enum("off")
        );

        let decls = [DECLS[0], MOTION_INTERPOLATION_SETTING];
        let mut store = SettingStore::new();
        let baseline = simulation_settings_digest(&decls, &store);
        for variant in ["off", "guarded-3d"] {
            store
                .set(
                    &MOTION_INTERPOLATION_SETTING,
                    SettingValue::Enum(variant.to_owned()),
                )
                .unwrap();
            assert_eq!(
                simulation_settings_digest(&decls, &store),
                baseline,
                "changing Presentation-scoped motion-interpolation to {variant} must never perturb simulation digest"
            );
        }
        assert!(matches!(
            store.set(
                &MOTION_INTERPOLATION_SETTING,
                SettingValue::Enum("always".into())
            ),
            Err(SettingValidationError::InvalidVariant {
                key: "motion-interpolation",
                ..
            })
        ));
    }
}
