//! Generalized declarative HUD-rect anchoring for 4:3, 16:9 widescreen, and
//! 21:9 ultrawide across all N64 titles.
//!
//! Extracted from `crates/fn64-shell/profiles/wm2000_nwxe/hud.rs`, this module
//! provides one shared geometric core for both execution boundaries:
//!
//! - **Guest-mutating hooks ([`HudHookScope::GuestMatrixMutation`]):** compute
//!   pre-compensated N64 RDP `G_TEXRECT` display-list words and packed s15.16
//!   orthographic `Mtx` elements in guest canvas coordinates so the widened
//!   display stretches HUD elements back to their exact native 4:3 proportions.
//!   Because these hooks mutate guest RDRAM, their [`fn64_ui::SettingDecl`] is
//!   classified mechanically as [`fn64_ui::SettingScope::Simulation`].
//! - **Viewport-anchored hooks ([`HudHookScope::ViewportPresentation`]):**
//!   transform native 4:3 HUD rects directly into host presentation viewport
//!   pixels without touching guest memory. Their [`fn64_ui::SettingDecl`] is
//!   classified mechanically as [`fn64_ui::SettingScope::Presentation`].
//!
//! For any display aspect `4:3`, `16:9`, or `21:9`, projecting a guest-space
//! anchored rect to a matching presentation viewport produces the exact same
//! screen-space coordinates as anchoring directly in viewport space.

use crate::video_config::CameraAspect;
use crate::zoom_fill::PresentationViewport;
use fn64_ui::{SettingDecl, SettingDefault, SettingKind, SettingScope};

/// Packed N64 s15.16 fixed-point `1.0`.
pub const N64_MTX_ONE: i32 = 1 << 16;

/// Maximum positive s5.10 fixed-point RDP texture coordinate step (`dsdx`/`dtdy`).
/// Values `>= 0x8000` are signed negative steps in RDP fixed-point.
const RDP_TEX_STEP_MAX_POS: u32 = 0x7fff;

/// Native N64 display aspect ratio (`4:3`).
const NATIVE_ASPECT: f64 = 4.0 / 3.0;

/// Declarative screen-edge or safe-area anchor for a HUD rectangle or
/// orthographic HUD projection layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HudAnchor {
    /// Pin horizontal placement to the left edge (or left safe-area inset)
    /// while preserving native 4:3 proportions.
    Left,
    /// Pin horizontal placement to the right edge (or right safe-area inset)
    /// while preserving native 4:3 proportions.
    Right,
    /// Preserve horizontal and vertical offsets around the target frame center
    /// while preserving native 4:3 proportions.
    Center,
    /// Pin vertical placement to the top edge (or top safe-area inset) and
    /// center horizontally while preserving native 4:3 proportions.
    Top,
    /// Pin vertical placement to the bottom edge (or bottom safe-area inset)
    /// and center horizontally while preserving native 4:3 proportions.
    Bottom,
    /// Fit and center the native 4:3 HUD space proportionally inside the
    /// configured [`SafeAreaInsets`] without stretching.
    SafeArea,
}

impl HudAnchor {
    pub const ALL: [Self; 6] = [
        Self::Left,
        Self::Right,
        Self::Center,
        Self::Top,
        Self::Bottom,
        Self::SafeArea,
    ];
}

/// Player-selectable HUD anchoring layout mode surfaced through a title's
/// declarative `hud-anchor` [`SettingDecl`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum HudAnchorMode {
    /// Respect each element's declared [`HudAnchor`], keeping 21:9 ultrawide
    /// edge elements inside the centered 16:9 safe band by default.
    #[default]
    SafeArea,
    /// Allow `Left`/`Right`/`Top`/`Bottom` elements to reach the full target
    /// frame edges (even on 21:9 ultrawide); `SafeArea` elements still obey
    /// their declared insets.
    ScreenEdges,
    /// Keep every HUD element inside the centered 4:3 pillarbox area even when
    /// the 3D camera is widened to 16:9 or 21:9.
    Original4x3,
}

impl HudAnchorMode {
    pub const ALL: [Self; 3] = [Self::SafeArea, Self::ScreenEdges, Self::Original4x3];

    pub const VARIANTS: &'static [(&'static str, &'static str)] = &[
        ("safe-area", "Safe Area"),
        ("edges", "Screen Edges"),
        ("original", "Original 4:3"),
    ];

    pub const fn as_setting_variant(self) -> &'static str {
        match self {
            Self::SafeArea => "safe-area",
            Self::ScreenEdges => "edges",
            Self::Original4x3 => "original",
        }
    }

    pub fn from_setting_variant(raw: &str) -> Option<Self> {
        match raw {
            "safe-area" => Some(Self::SafeArea),
            "edges" => Some(Self::ScreenEdges),
            "original" => Some(Self::Original4x3),
            _ => None,
        }
    }

    /// Resolve effective `(anchor, safe_area)` for one declared HUD element
    /// under the active display aspect and player-selected layout mode.
    pub fn resolve_element(
        self,
        decl: &HudRectDecl,
        aspect: CameraAspect,
    ) -> (HudAnchor, SafeAreaInsets) {
        match self {
            Self::Original4x3 => (HudAnchor::Center, SafeAreaInsets::NONE),
            Self::ScreenEdges => (decl.anchor, decl.safe_area),
            Self::SafeArea => match decl.anchor {
                HudAnchor::Left | HudAnchor::Right => {
                    let band =
                        SafeAreaInsets::centered_aspect_band(CameraAspect::Widescreen, aspect);
                    (decl.anchor, decl.safe_area.max_with(band))
                }
                other => (other, decl.safe_area),
            },
        }
    }
}

/// Execution boundary of a per-title HUD anchoring hook.
///
/// Maps mechanically to [`SettingScope`] so guest-mutating hooks cannot be
/// misclassified as presentation-only and viewport-anchored hooks cannot
/// pollute the lockstep simulation digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HudHookScope {
    /// Mutates guest RDRAM (RDP `G_TEXRECT` commands or N64 `Mtx` projection
    /// matrices). Always classified as [`SettingScope::Simulation`].
    GuestMatrixMutation,
    /// Transforms HUD rects strictly in host presentation viewport space
    /// without mutating guest memory. Always classified as
    /// [`SettingScope::Presentation`].
    ViewportPresentation,
}

impl HudHookScope {
    pub const fn setting_scope(self) -> SettingScope {
        match self {
            Self::GuestMatrixMutation => SettingScope::Simulation,
            Self::ViewportPresentation => SettingScope::Presentation,
        }
    }
}

/// Normalized safe-area insets as fractions of target width/height.
///
/// Invariant: every inset is finite and `>= 0.0`, with `left + right < 1.0`
/// and `top + bottom < 1.0`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SafeAreaInsets {
    pub left: f32,
    pub right: f32,
    pub top: f32,
    pub bottom: f32,
}

impl Default for SafeAreaInsets {
    fn default() -> Self {
        Self::NONE
    }
}

impl SafeAreaInsets {
    pub const NONE: Self = Self {
        left: 0.0,
        right: 0.0,
        top: 0.0,
        bottom: 0.0,
    };

    /// SMPTE RP 218 safe action area: 90% usable width/height (5% margin per edge).
    pub const ACTION_SAFE: Self = Self {
        left: 0.05,
        right: 0.05,
        top: 0.05,
        bottom: 0.05,
    };

    /// SMPTE RP 218 safe title area: 80% usable width/height (10% margin per edge).
    pub const TITLE_SAFE: Self = Self {
        left: 0.10,
        right: 0.10,
        top: 0.10,
        bottom: 0.10,
    };

    /// Construct validated safe-area insets. Panics loudly if any margin is
    /// non-finite, negative, or collapses the usable interior (`>= 1.0`).
    pub fn new(left: f32, right: f32, top: f32, bottom: f32) -> Self {
        let insets = Self {
            left,
            right,
            top,
            bottom,
        };
        insets.validate();
        insets
    }

    pub fn validate(&self) {
        for (name, val) in [
            ("left", self.left),
            ("right", self.right),
            ("top", self.top),
            ("bottom", self.bottom),
        ] {
            assert!(
                val.is_finite() && val >= 0.0,
                "SafeAreaInsets.{name} must be finite and >= 0.0 (got {val})"
            );
        }
        assert!(
            self.left + self.right < 1.0,
            "SafeAreaInsets horizontal margins collapse interior (left={}, right={})",
            self.left,
            self.right
        );
        assert!(
            self.top + self.bottom < 1.0,
            "SafeAreaInsets vertical margins collapse interior (top={}, bottom={})",
            self.top,
            self.bottom
        );
    }

    pub const fn is_zero(self) -> bool {
        self.left == 0.0 && self.right == 0.0 && self.top == 0.0 && self.bottom == 0.0
    }

    /// Compute symmetric horizontal insets that keep a centered `inner` aspect
    /// band inside a wider `outer` aspect (for example, keeping a 16:9 HUD band
    /// centered inside 21:9 ultrawide -> `left = right = 5/42`).
    pub fn centered_aspect_band(inner: CameraAspect, outer: CameraAspect) -> Self {
        let (in_n, in_d) = inner.ratio();
        let (out_n, out_d) = outer.ratio();
        let inner_r = f64::from(in_n) / f64::from(in_d);
        let outer_r = f64::from(out_n) / f64::from(out_d);
        if outer_r <= inner_r {
            return Self::NONE;
        }
        let margin = ((1.0 - inner_r / outer_r) * 0.5) as f32;
        Self::new(margin, margin, 0.0, 0.0)
    }

    /// Component-wise maximum of two safe-area inset specs.
    ///
    /// Traps loudly via [`Self::new`] if combining two asymmetric inset specs
    /// collapses the horizontal or vertical interior (`>= 1.0`).
    pub fn max_with(self, other: Self) -> Self {
        self.validate();
        other.validate();
        Self::new(
            self.left.max(other.left),
            self.right.max(other.right),
            self.top.max(other.top),
            self.bottom.max(other.bottom),
        )
    }
}

/// Native logical N64 HUD coordinate canvas (in pixels), displayed
/// anamorphically at the console's 4:3 aspect ratio (e.g. `480×240` for WM2000,
/// `320×240` for standard low-res N64 titles).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HudCanvas {
    pub width: u32,
    pub height: u32,
}

impl HudCanvas {
    pub const NTSC_320X240: Self = Self {
        width: 320,
        height: 240,
    };

    pub const NTSC_480X240: Self = Self {
        width: 480,
        height: 240,
    };

    pub const fn new(width: u32, height: u32) -> Self {
        assert!(width > 0 && height > 0, "HudCanvas dimensions must be > 0");
        Self { width, height }
    }
}

/// Axis-aligned rectangle in logical canvas pixels or host viewport pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HudRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl HudRect {
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub const fn from_u32(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x: x as f32,
            y: y as f32,
            width: width as f32,
            height: height as f32,
        }
    }

    pub fn validate(&self) {
        assert!(
            self.x.is_finite()
                && self.y.is_finite()
                && self.width.is_finite()
                && self.height.is_finite(),
            "HudRect coordinates must be finite: {self:?}"
        );
        assert!(
            self.width >= 0.0 && self.height >= 0.0,
            "HudRect dimensions must be non-negative: {self:?}"
        );
    }

    pub fn right(self) -> f32 {
        self.x + self.width
    }

    pub fn bottom(self) -> f32 {
        self.y + self.height
    }

    pub fn center_x(self) -> f32 {
        self.x + self.width * 0.5
    }

    pub fn center_y(self) -> f32 {
        self.y + self.height * 0.5
    }
}

/// Declarative specification of one title HUD element.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HudRectDecl {
    pub id: &'static str,
    pub rect: HudRect,
    pub anchor: HudAnchor,
    pub safe_area: SafeAreaInsets,
    /// Round anchored quarter-pixel horizontal/vertical bounds to integral
    /// pixels (required when a title's write journal expects integral rects).
    pub snap_integral_pixels: bool,
}

/// Declarative per-title HUD anchoring profile binding canvas size, hook
/// execution scope, and HUD rect rules.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TitleHudProfile {
    pub title_key: &'static str,
    pub canvas: HudCanvas,
    pub scope: HudHookScope,
    pub rects: &'static [HudRectDecl],
}

impl TitleHudProfile {
    pub const fn setting_scope(&self) -> SettingScope {
        self.scope.setting_scope()
    }

    /// Declarative `hud-anchor` setting whose `SettingScope` is mechanically
    /// determined by [`Self::scope`].
    pub const fn hud_setting_decl(&self) -> SettingDecl {
        hud_anchoring_setting_decl(self.scope)
    }

    /// Validate that every declared rect and safe-area spec remains valid across
    /// all `CameraAspect × HudAnchorMode` combinations so a runtime aspect or
    /// HUD-mode switch cannot panic unexpectedly.
    pub fn validate(&self) {
        assert!(
            !self.title_key.trim().is_empty(),
            "TitleHudProfile title_key must not be empty"
        );
        assert!(
            self.canvas.width > 0 && self.canvas.height > 0,
            "TitleHudProfile `{}` canvas dimensions must be > 0",
            self.title_key
        );
        self.hud_setting_decl().validate_schema();
        for decl in self.rects {
            decl.rect.validate();
            decl.safe_area.validate();
            for aspect in CameraAspect::ALL {
                for mode in HudAnchorMode::ALL {
                    let (anchor, safe_area) = mode.resolve_element(decl, aspect);
                    let _ = anchor_in_canvas(self.canvas, decl.rect, anchor, aspect, safe_area);
                    if self.scope == HudHookScope::GuestMatrixMutation {
                        let _ = anchor_rdp_texrect(
                            self.canvas,
                            decl.rect,
                            anchor,
                            aspect,
                            safe_area,
                            (0x0400, 0x0400),
                            decl.snap_integral_pixels,
                        );
                    }
                }
            }
        }
    }

    /// Anchor every declared rect in guest canvas space for `aspect` and `mode`.
    pub fn anchor_all_in_canvas(
        &self,
        aspect: CameraAspect,
        mode: HudAnchorMode,
    ) -> Vec<(&'static str, HudRect)> {
        self.rects
            .iter()
            .map(|decl| {
                let (anchor, safe_area) = mode.resolve_element(decl, aspect);
                (
                    decl.id,
                    anchor_in_canvas(self.canvas, decl.rect, anchor, aspect, safe_area),
                )
            })
            .collect()
    }

    /// Anchor every declared rect in host presentation viewport space without
    /// mutating guest state.
    pub fn anchor_all_in_viewport(
        &self,
        viewport: PresentationViewport,
        aspect: CameraAspect,
        mode: HudAnchorMode,
    ) -> Vec<(&'static str, HudRect)> {
        self.rects
            .iter()
            .map(|decl| {
                let (anchor, safe_area) = mode.resolve_element(decl, aspect);
                (
                    decl.id,
                    anchor_in_viewport(self.canvas, decl.rect, anchor, viewport, safe_area),
                )
            })
            .collect()
    }
}

/// Camera aspect enum variants shared by declarative `camera` settings.
pub const CAMERA_ASPECT_VARIANTS: &[(&str, &str)] = &[
    ("original", "Original 4:3"),
    ("widescreen", "Widescreen 16:9"),
    ("ultrawide", "Ultrawide 21:9"),
];

/// Build a declarative `SettingDecl` for per-title HUD anchoring with its
/// [`SettingScope`] mechanically classified from [`HudHookScope`].
pub const fn hud_anchoring_setting_decl(scope: HudHookScope) -> SettingDecl {
    SettingDecl {
        key: "hud-anchor",
        label: "HUD anchoring",
        description: match scope {
            HudHookScope::GuestMatrixMutation => {
                "Anchors guest HUD rectangles and orthographic matrices for 16:9 and 21:9."
            }
            HudHookScope::ViewportPresentation => {
                "Anchors viewport HUD elements for 16:9 and 21:9 without altering guest state."
            }
        },
        scope: scope.setting_scope(),
        requires_restart: false,
        kind: SettingKind::Enum {
            variants: HudAnchorMode::VARIANTS,
        },
        default: SettingDefault::Enum("safe-area"),
    }
}

/// Build the declarative `SettingDecl` for a title's guest game camera aspect
/// (`4:3`, `16:9`, `21:9`).
///
/// Widening the 3D camera mutates guest projection matrices regardless of
/// whether the title's HUD uses guest mutation or viewport anchoring, so
/// `camera` is unconditionally [`SettingScope::Simulation`].
pub const fn camera_aspect_setting_decl() -> SettingDecl {
    SettingDecl {
        key: "camera",
        label: "Game camera",
        description: "Widens the guest match projection matrix to 16:9 or 21:9.",
        scope: SettingScope::Simulation,
        requires_restart: false,
        kind: SettingKind::Enum {
            variants: CAMERA_ASPECT_VARIANTS,
        },
        default: SettingDefault::Enum("original"),
    }
}

/// Encoded RDP `G_TEXRECT` command words (`word0`, `word1`, `dsdx|dtdy` step).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RdpTexRectWords {
    /// `0xe400_0000 | (lrx << 12) | lry` (10.2 quarter-pixel lower-right).
    pub word0: u32,
    /// `(ulx << 12) | uly` (10.2 quarter-pixel upper-left).
    pub word1: u32,
    /// `(dsdx << 16) | dtdy` (s5.10 texture coordinate steps).
    pub step_word: u32,
}

impl RdpTexRectWords {
    pub const fn as_array(self) -> [u32; 3] {
        [self.word0, self.word1, self.step_word]
    }
}

/// Anchored N64 s15.16 orthographic `Mtx` horizontal & vertical terms
/// (`m[0]`, `m[5]`, `m[12]`, `m[13]`) mapping `[0..canvas.width, 0..canvas.height]`
/// into NDC `[-1..+1, +1..-1]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrthoMtxProjection {
    pub m0_x_scale: i32,
    pub m5_y_scale: i32,
    pub m12_x_translation: i32,
    pub m13_y_translation: i32,
}

#[derive(Debug, Clone, Copy)]
struct Affine2d {
    ax: f64,
    bx: f64,
    ay: f64,
    by: f64,
}

impl Affine2d {
    fn apply_rect(self, rect: HudRect) -> HudRect {
        HudRect {
            x: (self.ax * f64::from(rect.x) + self.bx) as f32,
            y: (self.ay * f64::from(rect.y) + self.by) as f32,
            width: (self.ax * f64::from(rect.width)) as f32,
            height: (self.ay * f64::from(rect.height)) as f32,
        }
    }
}

fn affine_for_scale_factors(
    w: f64,
    h: f64,
    sx: f64,
    sy: f64,
    anchor: HudAnchor,
    safe_area: SafeAreaInsets,
) -> Affine2d {
    safe_area.validate();
    let safe_x0 = f64::from(safe_area.left) * w;
    let safe_x1 = (1.0 - f64::from(safe_area.right)) * w;
    let safe_w = safe_x1 - safe_x0;
    let safe_cx = 0.5 * (safe_x0 + safe_x1);

    let safe_y0 = f64::from(safe_area.top) * h;
    let safe_y1 = (1.0 - f64::from(safe_area.bottom)) * h;
    let safe_h = safe_y1 - safe_y0;
    let safe_cy = 0.5 * (safe_y0 + safe_y1);

    match anchor {
        HudAnchor::Left => Affine2d {
            ax: sx,
            bx: safe_x0,
            ay: sy,
            by: safe_cy - 0.5 * h * sy,
        },
        HudAnchor::Right => Affine2d {
            ax: sx,
            bx: safe_x1 - w * sx,
            ay: sy,
            by: safe_cy - 0.5 * h * sy,
        },
        HudAnchor::Center => Affine2d {
            ax: sx,
            bx: safe_cx - 0.5 * w * sx,
            ay: sy,
            by: safe_cy - 0.5 * h * sy,
        },
        HudAnchor::Top => Affine2d {
            ax: sx,
            bx: safe_cx - 0.5 * w * sx,
            ay: sy,
            by: safe_y0,
        },
        HudAnchor::Bottom => Affine2d {
            ax: sx,
            bx: safe_cx - 0.5 * w * sx,
            ay: sy,
            by: safe_y1 - h * sy,
        },
        HudAnchor::SafeArea => {
            let fit = (safe_w / (w * sx)).min(safe_h / (h * sy)).min(1.0);
            let ax = sx * fit;
            let ay = sy * fit;
            Affine2d {
                ax,
                bx: safe_cx - 0.5 * w * ax,
                ay,
                by: safe_cy - 0.5 * h * ay,
            }
        }
    }
}

fn canvas_affine(
    canvas: HudCanvas,
    anchor: HudAnchor,
    aspect: CameraAspect,
    safe_area: SafeAreaInsets,
) -> Affine2d {
    assert!(
        canvas.width > 0 && canvas.height > 0,
        "HudCanvas dimensions must be > 0"
    );
    let (num, den) = aspect.horizontal_scale_ratio();
    let sx = f64::from(num) / f64::from(den);
    affine_for_scale_factors(
        f64::from(canvas.width),
        f64::from(canvas.height),
        sx,
        1.0,
        anchor,
        safe_area,
    )
}

/// Transform a native 4:3 `rect` into guest canvas coordinates pre-compensated
/// for horizontal stretch to `aspect` (`4:3`, `16:9`, or `21:9`).
pub fn anchor_in_canvas(
    canvas: HudCanvas,
    rect: HudRect,
    anchor: HudAnchor,
    aspect: CameraAspect,
    safe_area: SafeAreaInsets,
) -> HudRect {
    rect.validate();
    canvas_affine(canvas, anchor, aspect, safe_area).apply_rect(rect)
}

/// Transform a native 4:3 `rect` directly into host [`PresentationViewport`]
/// pixel coordinates without reading or writing guest memory (`Presentation`
/// scope).
///
/// Panics loudly if `viewport` has a zero width or height.
pub fn anchor_in_viewport(
    canvas: HudCanvas,
    rect: HudRect,
    anchor: HudAnchor,
    viewport: PresentationViewport,
    safe_area: SafeAreaInsets,
) -> HudRect {
    rect.validate();
    assert!(
        canvas.width > 0 && canvas.height > 0,
        "HudCanvas dimensions must be > 0"
    );
    assert!(
        viewport.width > 0 && viewport.height > 0,
        "anchor_in_viewport requires non-zero viewport dimensions (got {}x{})",
        viewport.width,
        viewport.height
    );
    let vp_w = f64::from(viewport.width);
    let vp_h = f64::from(viewport.height);
    let vp_aspect = vp_w / vp_h;
    let (sx, sy) = if vp_aspect >= NATIVE_ASPECT {
        (NATIVE_ASPECT / vp_aspect, 1.0)
    } else {
        (1.0, vp_aspect / NATIVE_ASPECT)
    };
    let canvas_w = f64::from(canvas.width);
    let canvas_h = f64::from(canvas.height);
    let affine = affine_for_scale_factors(canvas_w, canvas_h, sx, sy, anchor, safe_area);
    let in_canvas = affine.apply_rect(rect);
    let scale_x = vp_w / canvas_w;
    let scale_y = vp_h / canvas_h;
    HudRect {
        x: (f64::from(viewport.x) + f64::from(in_canvas.x) * scale_x) as f32,
        y: (f64::from(viewport.y) + f64::from(in_canvas.y) * scale_y) as f32,
        width: (f64::from(in_canvas.width) * scale_x) as f32,
        height: (f64::from(in_canvas.height) * scale_y) as f32,
    }
}

#[derive(Clone, Copy)]
struct TexRectBoundsCtx {
    max_q: u32,
    snap_integral: bool,
    rect: HudRect,
    anchor: HudAnchor,
    aspect: CameraAspect,
}

fn checked_quarter_pixels(axis: &'static str, px: f64, ctx: TexRectBoundsCtx) -> u32 {
    assert!(
        px >= 0.0,
        "anchor_rdp_texrect: negative anchored {axis}={px} for {:?} ({:?}, {:?}); \
         refusing silent clamp without S/T texcoord adjustment",
        ctx.rect,
        ctx.anchor,
        ctx.aspect
    );
    let q = px * 4.0;
    let rounded = if ctx.snap_integral {
        (q + 2.0).floor() as u64 & !3
    } else {
        q.round() as u64
    };
    assert!(
        rounded <= u64::from(ctx.max_q),
        "anchor_rdp_texrect: anchored {axis} quarter-pixel {rounded} exceeds 10.2 RDP limit {} \
         for {:?} ({:?}, {:?})",
        ctx.max_q,
        ctx.rect,
        ctx.anchor,
        ctx.aspect
    );
    rounded as u32
}

fn checked_span_quarter_pixels(
    axis: &'static str,
    span_px: f64,
    source_nonzero: bool,
    ctx: TexRectBoundsCtx,
) -> u32 {
    if !source_nonzero {
        return 0;
    }
    let rounded = checked_quarter_pixels(axis, span_px, ctx);
    // Keep non-zero HUD glyphs visible (at least 1 integral/quarter pixel) when
    // aspect compression would otherwise round a thin span down to zero.
    let min_span = if ctx.snap_integral { 4 } else { 1 };
    rounded.max(min_span)
}

fn checked_s5_10_step(axis: &'static str, step: u32) -> u16 {
    assert!(
        step <= RDP_TEX_STEP_MAX_POS,
        "anchor_rdp_texrect: {axis} step {step:#x} exceeds positive s5.10 limit {RDP_TEX_STEP_MAX_POS:#x}"
    );
    step as u16
}

/// Compute anchored N64 RDP `G_TEXRECT` command words (`word0`, `word1`,
/// `dsdx|dtdy`) for a declared HUD rectangle at `aspect`.
///
/// Matches WM2000 NWXE's measured 4:3 and 16:9 clock rectangles to the exact
/// bit while generalizing cleanly to `21:9` ultrawide and all six [`HudAnchor`]
/// modes. Traps loudly if anchoring produces negative coordinates, exceeds
/// 10.2 RDP coordinate bounds, or overflows positive s5.10 texture steps.
pub fn anchor_rdp_texrect(
    canvas: HudCanvas,
    rect: HudRect,
    anchor: HudAnchor,
    aspect: CameraAspect,
    safe_area: SafeAreaInsets,
    base_step: (u16, u16),
    snap_integral_pixels: bool,
) -> RdpTexRectWords {
    rect.validate();
    let _ = checked_s5_10_step("base_dsdx", u32::from(base_step.0));
    let _ = checked_s5_10_step("base_dtdy", u32::from(base_step.1));

    let affine = canvas_affine(canvas, anchor, aspect, safe_area);
    let anchored_x = affine.ax * f64::from(rect.x) + affine.bx;
    let anchored_y = affine.ay * f64::from(rect.y) + affine.by;
    let anchored_w = affine.ax * f64::from(rect.width);
    let anchored_h = affine.ay * f64::from(rect.height);

    let max_q = if snap_integral_pixels { 0x0ffc } else { 0x0fff };
    let ctx = TexRectBoundsCtx {
        max_q,
        snap_integral: snap_integral_pixels,
        rect,
        anchor,
        aspect,
    };
    let ulx = checked_quarter_pixels("ulx", anchored_x, ctx);
    let uly = checked_quarter_pixels("uly", anchored_y, ctx);
    let w_q = checked_span_quarter_pixels("width", anchored_w, rect.width > 0.0, ctx);
    let h_q = checked_span_quarter_pixels("height", anchored_h, rect.height > 0.0, ctx);
    let lrx = ulx + w_q;
    let lry = uly + h_q;
    assert!(
        lrx <= max_q && lry <= max_q,
        "anchor_rdp_texrect: lower-right ({lrx}, {lry}) exceeds 10.2 RDP limit {max_q} \
         for {rect:?} ({anchor:?}, {aspect:?})"
    );

    let (num, den) = aspect.horizontal_scale_ratio();
    let pure_aspect_scale = (affine.ax - f64::from(num) / f64::from(den)).abs() < 1e-12
        && (affine.ay - 1.0).abs() < 1e-12;
    let (dsdx, dtdy) = if pure_aspect_scale {
        let (step_num, step_den) = aspect.texel_step_ratio();
        let dsdx = checked_s5_10_step("dsdx", (u32::from(base_step.0) * step_num) / step_den);
        (dsdx, base_step.1)
    } else {
        let dsdx_f = (f64::from(base_step.0) / affine.ax).floor();
        let dtdy_f = (f64::from(base_step.1) / affine.ay).floor();
        assert!(
            dsdx_f <= f64::from(RDP_TEX_STEP_MAX_POS) && dtdy_f <= f64::from(RDP_TEX_STEP_MAX_POS),
            "anchor_rdp_texrect: scaled texture step ({dsdx_f}, {dtdy_f}) exceeds positive s5.10 limit {RDP_TEX_STEP_MAX_POS:#x}"
        );
        (dsdx_f as u16, dtdy_f as u16)
    };

    RdpTexRectWords {
        word0: 0xe400_0000 | (lrx << 12) | lry,
        word1: (ulx << 12) | uly,
        step_word: (u32::from(dsdx) << 16) | u32::from(dtdy),
    }
}

/// Compute anchored N64 s15.16 orthographic `Mtx` projection terms for a
/// `[0..canvas.width, 0..canvas.height]` HUD coordinate system.
///
/// Uses exact integer rational division (truncating toward zero) when
/// `safe_area.is_zero()` so 4:3, 16:9, and 21:9 match N64 `guOrtho` and
/// WM2000's measured meter matrices to the exact fixed-point LSB. Non-zero
/// `safe_area` insets follow the same truncation-toward-zero convention in
/// `f64`, which can differ by at most 1 LSB (`1/65536`) near exact integer
/// boundaries such as infinitesimal insets.
pub fn anchor_ortho_projection(
    canvas: HudCanvas,
    anchor: HudAnchor,
    aspect: CameraAspect,
    safe_area: SafeAreaInsets,
) -> OrthoMtxProjection {
    assert!(
        canvas.width > 0 && canvas.height > 0,
        "HudCanvas dimensions must be > 0"
    );
    safe_area.validate();
    let one = i64::from(N64_MTX_ONE);
    let w = i64::from(canvas.width);
    let h = i64::from(canvas.height);

    if safe_area.is_zero() {
        let (num, den) = aspect.horizontal_scale_ratio();
        let num = i64::from(num);
        let den = i64::from(den);
        let m0 = (2 * one * num) / (w * den);
        let m5 = (-2 * one) / h;
        let m12 = match anchor {
            HudAnchor::Left => -one,
            HudAnchor::Right => one - (2 * one * num) / den,
            HudAnchor::Center | HudAnchor::Top | HudAnchor::Bottom | HudAnchor::SafeArea => {
                -(one * num) / den
            }
        };
        return OrthoMtxProjection {
            m0_x_scale: m0 as i32,
            m5_y_scale: m5 as i32,
            m12_x_translation: m12 as i32,
            m13_y_translation: N64_MTX_ONE,
        };
    }

    let affine = canvas_affine(canvas, anchor, aspect, safe_area);
    let wf = f64::from(canvas.width);
    let hf = f64::from(canvas.height);
    let one_f = f64::from(N64_MTX_ONE);
    let m0 = ((2.0 * affine.ax / wf) * one_f).trunc() as i32;
    let m5 = ((-2.0 * affine.ay / hf) * one_f).trunc() as i32;
    let m12 = (((2.0 * affine.bx / wf) - 1.0) * one_f).trunc() as i32;
    let m13 = ((1.0 - (2.0 * affine.by / hf)) * one_f).trunc() as i32;
    OrthoMtxProjection {
        m0_x_scale: m0,
        m5_y_scale: m5,
        m12_x_translation: m12,
        m13_y_translation: m13,
    }
}

/// Read one native-endian 32-bit word from an RDRAM byte slice.
pub fn rdram_word(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

/// Read one signed s15.16 element `index` (`0..16`) from a packed N64 64-byte
/// `Mtx` stored in native-endian 32-bit RDRAM words.
pub fn read_n64_mtx_element(bytes: &[u8], matrix: usize, index: usize) -> Option<i32> {
    if index >= 16 {
        return None;
    }
    let at = matrix.checked_add((index / 2) * 4)?;
    let shift = if index.is_multiple_of(2) { 16 } else { 0 };
    let int = rdram_word(bytes, at)? >> shift;
    let fraction = (rdram_word(bytes, at.checked_add(32)?)? >> shift) & 0xffff;
    Some(((int << 16) | fraction) as i32)
}

/// Compute the updated `(word_offset, new_word)` writes required to set s15.16
/// element `index` (`0..16`) of a packed N64 `Mtx` in `bytes`.
///
/// Only words whose value actually changes are returned (`Some`), preserving
/// minimal write-journal traffic when integer halves stay unchanged.
pub fn n64_mtx_element_word_writes(
    bytes: &[u8],
    matrix: usize,
    index: usize,
    value: i32,
) -> Option<[Option<(usize, u32)>; 2]> {
    if index >= 16 {
        return None;
    }
    let int_at = matrix.checked_add((index / 2) * 4)?;
    let frac_at = int_at.checked_add(32)?;
    let int_cur = rdram_word(bytes, int_at)?;
    let frac_cur = rdram_word(bytes, frac_at)?;

    let raw = value as u32;
    let int_half = raw >> 16;
    let frac_half = raw & 0xffff;
    let (int_next, frac_next) = if index.is_multiple_of(2) {
        (
            (int_half << 16) | (int_cur & 0xffff),
            (frac_half << 16) | (frac_cur & 0xffff),
        )
    } else {
        (
            (int_cur & 0xffff_0000) | int_half,
            (frac_cur & 0xffff_0000) | frac_half,
        )
    };

    Some([
        (int_next != int_cur).then_some((int_at, int_next)),
        (frac_next != frac_cur).then_some((frac_at, frac_next)),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_ui::{simulation_settings_digest, SettingStore, SettingValue};

    const WM2000_CLOCK_X: [u32; 5] = [204, 219, 232, 245, 260];

    fn wm2000_clock_rect(x: u32) -> HudRect {
        HudRect::from_u32(x, 208, 16, 16)
    }

    #[test]
    fn wm2000_clock_texrects_match_exact_4x3_16x9_and_21x9_bytes() {
        let canvas = HudCanvas::NTSC_480X240;

        // 4:3 Original: exact match with legacy wm2000_nwxe/hud.rs
        for x in WM2000_CLOCK_X {
            let words = anchor_rdp_texrect(
                canvas,
                wm2000_clock_rect(x),
                HudAnchor::Bottom,
                CameraAspect::Original,
                SafeAreaInsets::NONE,
                (0x0400, 0x0400),
                true,
            );
            let left = 4 * x;
            assert_eq!(
                words.as_array(),
                [
                    0xe400_0380 | ((left + 64) << 12),
                    (left << 12) | 0x340,
                    0x0400_0400,
                ]
            );
        }

        // 16:9 Widescreen: bit-exact match with measured WM2000 NWXE contract
        let expected_16x9_left = [213u32, 224, 234, 244, 255];
        for (i, x) in WM2000_CLOCK_X.into_iter().enumerate() {
            let words = anchor_rdp_texrect(
                canvas,
                wm2000_clock_rect(x),
                HudAnchor::Bottom,
                CameraAspect::Widescreen,
                SafeAreaInsets::NONE,
                (0x0400, 0x0400),
                true,
            );
            if i == 0 {
                assert_eq!(words.word0, 0xe438_4380);
                assert_eq!(words.word1, 0x0035_4340);
                assert_eq!(words.step_word, 0x0555_0400);
            }
            let ulx = (words.word1 >> 12) & 0x0fff;
            let lrx = (words.word0 >> 12) & 0x0fff;
            assert_eq!(ulx, expected_16x9_left[i] * 4);
            assert_eq!(lrx, (expected_16x9_left[i] + 12) * 4);
            assert_eq!(words.step_word, 0x0555_0400);
        }

        // 21:9 Ultrawide: integral pixels, exact 7/4 texel step (0x0700),
        // monotonic horizontal ordering, centered around x=240.
        let expected_21x9_left = [219u32, 228, 235, 243, 251];
        for (i, x) in WM2000_CLOCK_X.into_iter().enumerate() {
            let words = anchor_rdp_texrect(
                canvas,
                wm2000_clock_rect(x),
                HudAnchor::Bottom,
                CameraAspect::Ultrawide,
                SafeAreaInsets::NONE,
                (0x0400, 0x0400),
                true,
            );
            let ulx = (words.word1 >> 12) & 0x0fff;
            let lrx = (words.word0 >> 12) & 0x0fff;
            assert_eq!(ulx % 4, 0, "integral quarter-pixel left");
            assert_eq!(lrx % 4, 0, "integral quarter-pixel right");
            assert_eq!(ulx, expected_21x9_left[i] * 4);
            assert_eq!(lrx, (expected_21x9_left[i] + 9) * 4);
            assert_eq!(words.step_word, 0x0700_0400);
        }
    }

    #[test]
    fn wm2000_ortho_projection_matches_exact_4x3_16x9_and_21x9_fixed_point() {
        let canvas = HudCanvas::NTSC_480X240;

        let p43 = anchor_ortho_projection(
            canvas,
            HudAnchor::SafeArea,
            CameraAspect::Original,
            SafeAreaInsets::NONE,
        );
        assert_eq!(p43.m0_x_scale, 273);
        assert_eq!(p43.m5_y_scale, -546);
        assert_eq!(p43.m12_x_translation, -65536);
        assert_eq!(p43.m13_y_translation, 65536);

        let p169 = anchor_ortho_projection(
            canvas,
            HudAnchor::SafeArea,
            CameraAspect::Widescreen,
            SafeAreaInsets::NONE,
        );
        assert_eq!(p169.m0_x_scale, 204);
        assert_eq!(p169.m5_y_scale, -546);
        assert_eq!(p169.m12_x_translation, -49152);
        assert_eq!(p169.m13_y_translation, 65536);

        let p219 = anchor_ortho_projection(
            canvas,
            HudAnchor::SafeArea,
            CameraAspect::Ultrawide,
            SafeAreaInsets::NONE,
        );
        assert_eq!(p219.m0_x_scale, 156);
        assert_eq!(p219.m5_y_scale, -546);
        assert_eq!(p219.m12_x_translation, -37449);
        assert_eq!(p219.m13_y_translation, 65536);
    }

    #[test]
    fn all_six_anchors_preserve_edge_invariants_and_proportions_in_16x9_and_21x9() {
        let canvas = HudCanvas::NTSC_320X240;
        let rect = HudRect::from_u32(20, 16, 48, 24);

        for aspect in CameraAspect::ALL {
            let (num, den) = aspect.horizontal_scale_ratio();
            let sx = f32::from(num as u16) / f32::from(den as u16);

            // Left: left margin scales by sx (exact display-space preservation).
            let left =
                anchor_in_canvas(canvas, rect, HudAnchor::Left, aspect, SafeAreaInsets::NONE);
            assert!((left.x - rect.x * sx).abs() < 1e-4);
            assert!((left.width - rect.width * sx).abs() < 1e-4);
            assert!((left.y - rect.y).abs() < 1e-4);
            assert!((left.height - rect.height).abs() < 1e-4);

            // Right: right margin (canvas.width - right) scales by sx.
            let right =
                anchor_in_canvas(canvas, rect, HudAnchor::Right, aspect, SafeAreaInsets::NONE);
            let native_right_margin = canvas.width as f32 - rect.right();
            let anchored_right_margin = canvas.width as f32 - right.right();
            assert!((anchored_right_margin - native_right_margin * sx).abs() < 1e-4);
            assert!((right.width - rect.width * sx).abs() < 1e-4);

            // Center: center offset from canvas center scales by sx.
            let center = anchor_in_canvas(
                canvas,
                rect,
                HudAnchor::Center,
                aspect,
                SafeAreaInsets::NONE,
            );
            let native_cx_off = rect.center_x() - canvas.width as f32 * 0.5;
            let anchored_cx_off = center.center_x() - canvas.width as f32 * 0.5;
            assert!((anchored_cx_off - native_cx_off * sx).abs() < 1e-4);
            assert!((center.width - rect.width * sx).abs() < 1e-4);

            // Top: pinned to top safe inset; Bottom: pinned to bottom safe inset.
            let insets = SafeAreaInsets::ACTION_SAFE;
            let top = anchor_in_canvas(canvas, rect, HudAnchor::Top, aspect, insets);
            assert!((top.y - (insets.top * canvas.height as f32 + rect.y)).abs() < 1e-4);
            assert!((top.width - rect.width * sx).abs() < 1e-4);

            let bottom = anchor_in_canvas(canvas, rect, HudAnchor::Bottom, aspect, insets);
            let expected_bottom = (1.0 - insets.bottom) * canvas.height as f32
                - (canvas.height as f32 - rect.bottom());
            assert!((bottom.bottom() - expected_bottom).abs() < 1e-4);
            assert!((bottom.width - rect.width * sx).abs() < 1e-4);

            // SafeArea: full-canvas rect stays strictly inside safe margins with
            // zero aspect distortion for both ACTION_SAFE (5%) and TITLE_SAFE (10%).
            let full = HudRect::from_u32(0, 0, canvas.width, canvas.height);
            for safe_insets in [SafeAreaInsets::ACTION_SAFE, SafeAreaInsets::TITLE_SAFE] {
                let safe = anchor_in_canvas(canvas, full, HudAnchor::SafeArea, aspect, safe_insets);
                assert!(safe.x >= safe_insets.left * canvas.width as f32 - 1e-4);
                assert!(safe.right() <= (1.0 - safe_insets.right) * canvas.width as f32 + 1e-4);
                assert!(safe.y >= safe_insets.top * canvas.height as f32 - 1e-4);
                assert!(safe.bottom() <= (1.0 - safe_insets.bottom) * canvas.height as f32 + 1e-4);
                let display_aspect = (safe.width / sx) / safe.height;
                let native_box_aspect = canvas.width as f32 / canvas.height as f32;
                assert!((display_aspect - native_box_aspect).abs() < 1e-4);
            }
        }
    }

    #[test]
    fn guest_canvas_and_host_viewport_anchoring_are_mathematically_equivalent() {
        let canvas = HudCanvas::NTSC_480X240;
        let rect = HudRect::from_u32(36, 20, 80, 24);
        let cases = [
            (
                CameraAspect::Original,
                PresentationViewport {
                    x: 100,
                    y: 40,
                    width: 1440,
                    height: 1080,
                },
            ),
            (
                CameraAspect::Widescreen,
                PresentationViewport {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
            ),
            (
                CameraAspect::Ultrawide,
                PresentationViewport {
                    x: 20,
                    y: 10,
                    width: 2520,
                    height: 1080,
                },
            ),
        ];

        for (aspect, vp) in cases {
            for anchor in HudAnchor::ALL {
                for safe_area in [
                    SafeAreaInsets::NONE,
                    SafeAreaInsets::ACTION_SAFE,
                    SafeAreaInsets::TITLE_SAFE,
                ] {
                    let in_canvas = anchor_in_canvas(canvas, rect, anchor, aspect, safe_area);
                    let projected = HudRect {
                        x: vp.x as f32 + in_canvas.x / canvas.width as f32 * vp.width as f32,
                        y: vp.y as f32 + in_canvas.y / canvas.height as f32 * vp.height as f32,
                        width: in_canvas.width / canvas.width as f32 * vp.width as f32,
                        height: in_canvas.height / canvas.height as f32 * vp.height as f32,
                    };
                    let direct = anchor_in_viewport(canvas, rect, anchor, vp, safe_area);
                    assert!(
                        (projected.x - direct.x).abs() < 1e-2
                            && (projected.y - direct.y).abs() < 1e-2
                            && (projected.width - direct.width).abs() < 1e-2
                            && (projected.height - direct.height).abs() < 1e-2,
                        "mismatch for {aspect:?} {anchor:?} {safe_area:?}: projected={projected:?} direct={direct:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn ultrawide_safe_area_mode_clamps_left_right_edges_to_16x9_band() {
        let decl_left = HudRectDecl {
            id: "health",
            rect: HudRect::from_u32(16, 16, 64, 12),
            anchor: HudAnchor::Left,
            safe_area: SafeAreaInsets::NONE,
            snap_integral_pixels: false,
        };
        let canvas = HudCanvas::NTSC_320X240;

        let (a_safe, inset_safe) =
            HudAnchorMode::SafeArea.resolve_element(&decl_left, CameraAspect::Ultrawide);
        let r_safe = anchor_in_canvas(
            canvas,
            decl_left.rect,
            a_safe,
            CameraAspect::Ultrawide,
            inset_safe,
        );

        let (a_edge, inset_edge) =
            HudAnchorMode::ScreenEdges.resolve_element(&decl_left, CameraAspect::Ultrawide);
        let r_edge = anchor_in_canvas(
            canvas,
            decl_left.rect,
            a_edge,
            CameraAspect::Ultrawide,
            inset_edge,
        );

        let (a_orig, inset_orig) =
            HudAnchorMode::Original4x3.resolve_element(&decl_left, CameraAspect::Ultrawide);
        let r_orig = anchor_in_canvas(
            canvas,
            decl_left.rect,
            a_orig,
            CameraAspect::Ultrawide,
            inset_orig,
        );

        // On 21:9, ScreenEdges is furthest left, SafeArea sits inside the 16:9
        // band, and Original4x3 sits furthest inward inside the 4:3 band.
        assert!(r_edge.x < r_safe.x && r_safe.x < r_orig.x);
    }

    #[test]
    fn setting_decl_classifies_guest_mutation_as_simulation_and_viewport_as_presentation() {
        static SAMPLE_RECTS: [HudRectDecl; 2] = [
            HudRectDecl {
                id: "health-left",
                rect: HudRect::from_u32(16, 16, 64, 12),
                anchor: HudAnchor::Left,
                safe_area: SafeAreaInsets::NONE,
                snap_integral_pixels: false,
            },
            HudRectDecl {
                id: "clock-bottom",
                rect: HudRect::from_u32(204, 208, 16, 16),
                anchor: HudAnchor::Bottom,
                safe_area: SafeAreaInsets::NONE,
                snap_integral_pixels: true,
            },
        ];
        let guest_profile = TitleHudProfile {
            title_key: "sample-guest-hud",
            canvas: HudCanvas::NTSC_480X240,
            scope: HudHookScope::GuestMatrixMutation,
            rects: &SAMPLE_RECTS,
        };
        let viewport_profile = TitleHudProfile {
            title_key: "sample-viewport-hud",
            canvas: HudCanvas::NTSC_320X240,
            scope: HudHookScope::ViewportPresentation,
            rects: &SAMPLE_RECTS,
        };
        guest_profile.validate();
        viewport_profile.validate();

        let camera = camera_aspect_setting_decl();
        camera.validate_schema();
        assert_eq!(camera.scope, SettingScope::Simulation);

        let guest_hud = guest_profile.hud_setting_decl();
        assert_eq!(guest_hud.scope, SettingScope::Simulation);

        let vp_hud = viewport_profile.hud_setting_decl();
        assert_eq!(vp_hud.scope, SettingScope::Presentation);

        // GuestMatrixMutation HUD setting MUST alter the mechanical simulation digest.
        let guest_decls = [camera, guest_hud];
        let mut guest_store = SettingStore::new();
        let d0 = simulation_settings_digest(&guest_decls, &guest_store);
        guest_store
            .set(&guest_hud, SettingValue::Enum("edges".into()))
            .expect("valid hud-anchor variant");
        let d1 = simulation_settings_digest(&guest_decls, &guest_store);
        assert_ne!(d0, d1);
        guest_store
            .set(&camera, SettingValue::Enum("ultrawide".into()))
            .expect("valid ultrawide camera variant");
        let d2 = simulation_settings_digest(&guest_decls, &guest_store);
        assert_ne!(d1, d2);

        // ViewportPresentation HUD setting MUST NOT alter the simulation digest,
        // while still producing distinct anchored viewport rects per mode/aspect.
        let vp_decls = [camera, vp_hud];
        let mut vp_store = SettingStore::new();
        let v0 = simulation_settings_digest(&vp_decls, &vp_store);
        vp_store
            .set(&vp_hud, SettingValue::Enum("edges".into()))
            .expect("valid hud-anchor variant");
        assert_eq!(simulation_settings_digest(&vp_decls, &vp_store), v0);
        let vp = PresentationViewport {
            x: 0,
            y: 0,
            width: 2520,
            height: 1080,
        };
        let safe_rects = viewport_profile.anchor_all_in_viewport(
            vp,
            CameraAspect::Ultrawide,
            HudAnchorMode::SafeArea,
        );
        let edge_rects = viewport_profile.anchor_all_in_viewport(
            vp,
            CameraAspect::Ultrawide,
            HudAnchorMode::ScreenEdges,
        );
        assert_ne!(safe_rects[0].1, edge_rects[0].1);
        assert!(edge_rects[0].1.x < safe_rects[0].1.x);

        // Camera remains Simulation even alongside a Presentation HUD hook.
        vp_store
            .set(&camera, SettingValue::Enum("ultrawide".into()))
            .expect("valid ultrawide camera variant");
        assert_ne!(simulation_settings_digest(&vp_decls, &vp_store), v0);
    }

    #[test]
    fn n64_mtx_element_writes_skip_unchanged_integer_half_and_update_when_sign_changes() {
        let mut bytes = vec![0u8; 64];
        let write_word = |buf: &mut [u8], off: usize, val: u32| {
            buf[off..off + 4].copy_from_slice(&val.to_ne_bytes());
        };
        // Seed element 12 with -1.0 (-65536 = 0xffff_0000).
        write_word(&mut bytes, 24, 0xffff_0000);
        write_word(&mut bytes, 56, 0x0000_1234);
        assert_eq!(read_n64_mtx_element(&bytes, 0, 12), Some(-65536));

        // Transition -1.0 -> -0.75 (-49152 = 0xffff_4000): integer half unchanged!
        let writes = n64_mtx_element_word_writes(&bytes, 0, 12, -49152).unwrap();
        assert_eq!(writes[0], None);
        assert_eq!(writes[1], Some((56, 0x4000_1234)));

        // Transition -1.0 -> +0.25 (+16384 = 0x0000_4000): BOTH halves update!
        let writes_pos = n64_mtx_element_word_writes(&bytes, 0, 12, 16384).unwrap();
        assert_eq!(writes_pos[0], Some((24, 0x0000_0000)));
        assert_eq!(writes_pos[1], Some((56, 0x4000_1234)));
        for (off, val) in writes_pos.into_iter().flatten() {
            write_word(&mut bytes, off, val);
        }
        assert_eq!(read_n64_mtx_element(&bytes, 0, 12), Some(16384));
        // Neighboring odd element 13's low halfwords stay intact.
        assert_eq!(rdram_word(&bytes, 56), Some(0x4000_1234));
    }

    #[test]
    #[should_panic(expected = "horizontal margins collapse interior")]
    fn invalid_safe_area_insets_trap_loudly() {
        let _ = SafeAreaInsets::new(0.6, 0.5, 0.0, 0.0);
    }

    #[test]
    #[should_panic(expected = "horizontal margins collapse interior")]
    fn profile_validate_catches_asymmetric_insets_that_collapse_on_ultrawide() {
        static BAD_RECTS: [HudRectDecl; 1] = [HudRectDecl {
            id: "asymmetric-left",
            rect: HudRect::from_u32(16, 16, 32, 16),
            anchor: HudAnchor::Left,
            safe_area: SafeAreaInsets {
                left: 0.0,
                right: 0.90,
                top: 0.0,
                bottom: 0.0,
            },
            snap_integral_pixels: false,
        }];
        let bad = TitleHudProfile {
            title_key: "bad-ultrawide-insets",
            canvas: HudCanvas::NTSC_320X240,
            scope: HudHookScope::ViewportPresentation,
            rects: &BAD_RECTS,
        };
        bad.validate();
    }

    #[test]
    #[should_panic(expected = "negative anchored uly")]
    fn anchor_rdp_texrect_traps_loudly_on_negative_anchored_coordinate() {
        let _ = anchor_rdp_texrect(
            HudCanvas::NTSC_320X240,
            HudRect::from_u32(16, 0, 32, 16),
            HudAnchor::Bottom,
            CameraAspect::Widescreen,
            SafeAreaInsets::ACTION_SAFE,
            (0x0400, 0x0400),
            false,
        );
    }

    #[test]
    #[should_panic(expected = "exceeds positive s5.10 limit")]
    fn anchor_rdp_texrect_traps_loudly_on_signed_s5_10_step_overflow() {
        let _ = anchor_rdp_texrect(
            HudCanvas::NTSC_320X240,
            HudRect::from_u32(16, 16, 32, 16),
            HudAnchor::Center,
            CameraAspect::Ultrawide,
            SafeAreaInsets::NONE,
            (0x5000, 0x0400),
            false,
        );
    }

    #[test]
    #[should_panic(expected = "requires non-zero viewport dimensions")]
    fn anchor_in_viewport_traps_loudly_on_zero_viewport() {
        let _ = anchor_in_viewport(
            HudCanvas::NTSC_320X240,
            HudRect::from_u32(16, 16, 32, 16),
            HudAnchor::Center,
            PresentationViewport {
                x: 0,
                y: 0,
                width: 0,
                height: 720,
            },
            SafeAreaInsets::NONE,
        );
    }

    #[test]
    fn ortho_projection_maps_edge_and_safe_area_anchors_accurately_to_ndc() {
        let canvas = HudCanvas::NTSC_480X240;
        let eval_x = |p: OrthoMtxProjection, x: f64| -> f64 {
            (f64::from(p.m0_x_scale) / f64::from(N64_MTX_ONE)) * x
                + (f64::from(p.m12_x_translation) / f64::from(N64_MTX_ONE))
        };
        let eval_y = |p: OrthoMtxProjection, y: f64| -> f64 {
            (f64::from(p.m5_y_scale) / f64::from(N64_MTX_ONE)) * y
                + (f64::from(p.m13_y_translation) / f64::from(N64_MTX_ONE))
        };

        for aspect in [CameraAspect::Widescreen, CameraAspect::Ultrawide] {
            let p_left =
                anchor_ortho_projection(canvas, HudAnchor::Left, aspect, SafeAreaInsets::NONE);
            assert!((eval_x(p_left, 0.0) - (-1.0)).abs() < 1e-3);

            let p_right =
                anchor_ortho_projection(canvas, HudAnchor::Right, aspect, SafeAreaInsets::NONE);
            assert!((eval_x(p_right, 480.0) - 1.0).abs() < 2e-2);

            let p_top = anchor_ortho_projection(
                canvas,
                HudAnchor::Top,
                aspect,
                SafeAreaInsets::ACTION_SAFE,
            );
            assert!((eval_y(p_top, 0.0) - 0.90).abs() < 1e-3);

            let p_bottom = anchor_ortho_projection(
                canvas,
                HudAnchor::Bottom,
                aspect,
                SafeAreaInsets::ACTION_SAFE,
            );
            assert!((eval_y(p_bottom, 240.0) - (-0.90)).abs() < 2e-2);
        }
    }
}
