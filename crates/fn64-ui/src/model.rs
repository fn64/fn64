//! Pure UI data boundary: [`UiSnapshot`] in, [`UiCommand`] out.
//!
//! Every enum and struct here is independent of `fn64-shell`'s persistence,
//! CLI parser, `fn64-render-wgpu`, and `gilrs`, so `fn64-ui` stays a lean leaf
//! crate that any shell or platform host can depend on by path.

/// Every N64 controller button, in the overlay's display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum N64Button {
    A,
    B,
    Start,
    Z,
    L,
    R,
    CUp,
    CDown,
    CLeft,
    CRight,
    DUp,
    DDown,
    DLeft,
    DRight,
}

impl N64Button {
    pub const ALL: [N64Button; 14] = [
        N64Button::A,
        N64Button::B,
        N64Button::Start,
        N64Button::Z,
        N64Button::L,
        N64Button::R,
        N64Button::CUp,
        N64Button::CDown,
        N64Button::CLeft,
        N64Button::CRight,
        N64Button::DUp,
        N64Button::DDown,
        N64Button::DLeft,
        N64Button::DRight,
    ];

    /// Dense index matching [`Self::ALL`].
    pub const fn index(self) -> usize {
        match self {
            N64Button::A => 0,
            N64Button::B => 1,
            N64Button::Start => 2,
            N64Button::Z => 3,
            N64Button::L => 4,
            N64Button::R => 5,
            N64Button::CUp => 6,
            N64Button::CDown => 7,
            N64Button::CLeft => 8,
            N64Button::CRight => 9,
            N64Button::DUp => 10,
            N64Button::DDown => 11,
            N64Button::DLeft => 12,
            N64Button::DRight => 13,
        }
    }

    /// Display label, matching the console's own labeling.
    pub const fn label(self) -> &'static str {
        match self {
            N64Button::A => "A",
            N64Button::B => "B",
            N64Button::Start => "Start",
            N64Button::Z => "Z",
            N64Button::L => "L",
            N64Button::R => "R",
            N64Button::CUp => "C-Up",
            N64Button::CDown => "C-Down",
            N64Button::CLeft => "C-Left",
            N64Button::CRight => "C-Right",
            N64Button::DUp => "D-Up",
            N64Button::DDown => "D-Down",
            N64Button::DLeft => "D-Left",
            N64Button::DRight => "D-Right",
        }
    }

    /// N64 `OSContPad.button` bitmask (public libultra `osContGetReadData` layout).
    pub const fn bit(self) -> u16 {
        match self {
            N64Button::A => 0x8000,
            N64Button::B => 0x4000,
            N64Button::Z => 0x2000,
            N64Button::Start => 0x1000,
            N64Button::DUp => 0x0800,
            N64Button::DDown => 0x0400,
            N64Button::DLeft => 0x0200,
            N64Button::DRight => 0x0100,
            N64Button::L => 0x0020,
            N64Button::R => 0x0010,
            N64Button::CUp => 0x0008,
            N64Button::CDown => 0x0004,
            N64Button::CLeft => 0x0002,
            N64Button::CRight => 0x0001,
        }
    }
}

/// Live N64 controller sample rendered by the Presentation-only input visualizer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControllerVisualizerState {
    /// 1-based N64 controller port (`1..=4`).
    pub port: u8,
    /// Raw N64 `OSContPad.button` bitmask.
    pub buttons: u16,
    /// Signed analog X deflection (`+x` right, typical full deflection `±80`).
    pub stick_x: i8,
    /// Signed analog Y deflection (`+y` up, typical full deflection `±80`).
    pub stick_y: i8,
    /// True when the Rumble Pak motor is active on this port.
    pub rumble_active: bool,
}

impl Default for ControllerVisualizerState {
    fn default() -> Self {
        Self {
            port: 1,
            buttons: 0,
            stick_x: 0,
            stick_y: 0,
            rumble_active: false,
        }
    }
}

impl ControllerVisualizerState {
    pub const fn from_raw(buttons: u16, stick_x: i8, stick_y: i8) -> Self {
        Self {
            port: 1,
            buttons,
            stick_x,
            stick_y,
            rumble_active: false,
        }
    }

    /// Set the displayed 1-based controller port (`1..=4`). Panics loudly if out of range.
    pub fn with_port(mut self, port: u8) -> Self {
        assert!(
            (1..=4).contains(&port),
            "ControllerVisualizerState::with_port: port {port} out of range 1..=4"
        );
        self.port = port;
        self
    }

    pub const fn with_rumble(mut self, rumble_active: bool) -> Self {
        self.rumble_active = rumble_active;
        self
    }

    pub const fn is_pressed(self, button: N64Button) -> bool {
        (self.buttons & button.bit()) != 0
    }

    /// Normalize `(stick_x, stick_y)` against N64's ±80 reference range, clamped
    /// to `[-1.0, 1.0]` per axis for schematic painting.
    pub fn normalized_stick(self) -> (f32, f32) {
        let scale = crate::input_visualizer::N64_STICK_VISUAL_SCALE;
        let x = (f32::from(self.stick_x) / scale).clamp(-1.0, 1.0);
        let y = (f32::from(self.stick_y) / scale).clamp(-1.0, 1.0);
        (x, y)
    }
}

/// Screen anchor corner for the live N64 controller input visualizer overlay.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum InputVisualizerPosition {
    /// Bottom-left corner (default: clear of the top-left F3 HUD).
    #[default]
    BottomLeft,
    BottomRight,
    TopRight,
}

/// Immutable snapshot handed to the Presentation-only input visualizer overlay.
///
/// Presence in [`UiSnapshot::input_visualizer`] controls visibility (`None` =
/// hidden, `Some(_)` = visible) so there is a single source of truth.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InputVisualizerSnapshot {
    pub position: InputVisualizerPosition,
    pub state: ControllerVisualizerState,
}

/// The four keyboard directions that drive the analog stick.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StickDir {
    Up,
    Down,
    Left,
    Right,
}

impl StickDir {
    pub const ALL: [StickDir; 4] = [
        StickDir::Up,
        StickDir::Down,
        StickDir::Left,
        StickDir::Right,
    ];

    /// Dense index matching [`Self::ALL`].
    pub const fn index(self) -> usize {
        match self {
            StickDir::Up => 0,
            StickDir::Down => 1,
            StickDir::Left => 2,
            StickDir::Right => 3,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            StickDir::Up => "Stick Up",
            StickDir::Down => "Stick Down",
            StickDir::Left => "Stick Left",
            StickDir::Right => "Stick Right",
        }
    }
}

/// A rebindable keyboard slot: an N64 button or a stick direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BindTarget {
    Button(N64Button),
    Stick(StickDir),
}

/// What the next input event will be bound to, once armed by clicking a
/// binding slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capture {
    Key(BindTarget),
    Pad(N64Button),
}

/// Outcome of resolving an armed capture against an arriving key event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureResolution {
    BindKey(BindTarget),
    UnbindKey(BindTarget),
    UnbindPad(N64Button),
}

/// Which settings tab the overlay is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tab {
    #[default]
    Input,
    Video,
    Audio,
    Netplay,
    /// Opt-in diagnostics & Flight Recorder tab. Hidden and unreachable unless
    /// the host supplies `UiSnapshot::debug = Some(...)`.
    Debug,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CameraAspect {
    #[default]
    Original,
    Widescreen,
    Ultrawide,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DisplayFilter {
    #[default]
    Sharp,
    Smooth,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RenderResolution {
    #[default]
    Native,
    Double,
    Quadruple,
}

impl RenderResolution {
    pub const fn factor(self) -> u32 {
        match self {
            Self::Native => 1,
            Self::Double => 2,
            Self::Quadruple => 4,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UpscaleStyle {
    #[default]
    CrispHd,
    NativeMatch,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SpriteFilter {
    Off,
    Smooth,
    #[default]
    EdgeSmooth,
    Smart2d,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AntiAliasing {
    #[default]
    Off,
    Fxaa,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MsaaMode {
    Off,
    #[default]
    X4,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CrtMode {
    #[default]
    Off,
    Scanlines,
    ApertureGrille,
    StudioMonitor,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HdrMode {
    #[default]
    Off,
    Auto,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RemasterLightingMode {
    #[default]
    Off,
    Subtle,
}

/// Explicit opt-in 120 Hz guarded 3D transform interpolation policy.
///
/// Separate from [`FrameRateTarget`]: selecting `120 Hz` alone paces display
/// output without consenting to the one-source-frame (17–50 ms) visual delay
/// required for 3D motion interpolation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum MotionInterpolation {
    /// Disabled (default for all new and existing configs).
    #[default]
    Off,
    /// Guarded 3D transform interpolation on proven HLE scenes (requires
    /// 120 Hz target, visible eligible wgpu surface, 2× Direct, MSAA off).
    Guarded3d,
}

impl MotionInterpolation {
    pub const fn is_enabled(self) -> bool {
        matches!(self, Self::Guarded3d)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Guarded3d => "Guarded 3D",
        }
    }

    pub const fn setting_variant(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Guarded3d => "guarded-3d",
        }
    }

    pub fn from_setting_variant(raw: &str) -> Option<Self> {
        match raw {
            "off" => Some(Self::Off),
            "guarded-3d" => Some(Self::Guarded3d),
            _ => None,
        }
    }
}

/// Honest latency disclosure shown beside the "Smooth 3D motion" control.
pub const SMOOTH_3D_MOTION_DISCLOSURE: &str =
    "Adds one game frame of visual delay, about 17–50 ms. Audio and input stay live. Unsupported scenes use native motion.";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum FrameRateTarget {
    #[default]
    Native,
    Hz30,
    Hz60,
    Hz120,
}

impl FrameRateTarget {
    pub const ALL: [Self; 4] = [Self::Native, Self::Hz30, Self::Hz60, Self::Hz120];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Native => "Native",
            Self::Hz30 => "30 Hz",
            Self::Hz60 => "60 Hz",
            Self::Hz120 => "120 Hz",
        }
    }

    pub const fn setting_variant(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Hz30 => "30hz",
            Self::Hz60 => "60hz",
            Self::Hz120 => "120hz",
        }
    }

    pub fn from_setting_variant(raw: &str) -> Option<Self> {
        match raw {
            "native" => Some(Self::Native),
            "30hz" => Some(Self::Hz30),
            "60hz" => Some(Self::Hz60),
            "120hz" => Some(Self::Hz120),
            _ => None,
        }
    }
}

/// UI-layer mirror of automatic runtime frame-rate compatibility diagnostics
/// (keeps `fn64-ui` a lean leaf crate independent of `fn64-render-wgpu`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NativeMotionLimitReason {
    NativeTargetSelected,
    LleOrCustomMicrocode,
    Pure2dNo3dMatrices,
    AwaitingHle3dObservation,
    TargetMatchesObservedCadence {
        target: FrameRateTarget,
        observed_hz: std::num::NonZeroU16,
    },
    Hle3dReadyInterpolationInactive {
        observed_hz: std::num::NonZeroU16,
        active_3d_matrices: std::num::NonZeroU32,
    },
}

/// Validated percentage (`0..=100`) of CPU-skinned vertex churn under static matrices.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VertexChurnPercent(u8);

impl VertexChurnPercent {
    pub const fn try_new(percent: u8) -> Option<Self> {
        if percent <= 100 {
            Some(Self(percent))
        } else {
            None
        }
    }

    pub const fn get(self) -> u8 {
        self.0
    }
}

/// UI-layer mirror of automatic frame-rate compatibility advisories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FrameRateCompatibilityWarning {
    TargetBelowObservedCadence {
        target: FrameRateTarget,
        observed_hz: std::num::NonZeroU16,
    },
    CpuSkinnedVertexChurn {
        churn: VertexChurnPercent,
    },
    FramebufferFeedbackDetected,
    UnstableTransformCorrespondence,
}

/// Automatic runtime frame-rate compatibility status displayed in the Video
/// settings tab and F3 HUD.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FrameRateCompatibility {
    Supported {
        observed_logic_hz: std::num::NonZeroU16,
        active_3d_matrices: std::num::NonZeroU32,
    },
    LimitedToNativeMotion(NativeMotionLimitReason),
    Warning(FrameRateCompatibilityWarning),
}

impl Default for FrameRateCompatibility {
    fn default() -> Self {
        Self::LimitedToNativeMotion(NativeMotionLimitReason::NativeTargetSelected)
    }
}

impl FrameRateCompatibility {
    pub const fn short_badge(self) -> &'static str {
        match self {
            Self::Supported { .. } => "Supported",
            Self::LimitedToNativeMotion(_) => "Native motion",
            Self::Warning(_) => "Warning",
        }
    }

    pub fn detail_text(self) -> String {
        match self {
            Self::Supported {
                observed_logic_hz,
                active_3d_matrices,
            } => format!(
                "HLE 3D interpolation active ({} Hz native, {} 3D matrices). Game speed is 1.0x.",
                observed_logic_hz.get(),
                active_3d_matrices.get()
            ),
            Self::LimitedToNativeMotion(reason) => match reason {
                NativeMotionLimitReason::NativeTargetSelected => {
                    "Presenting at native guest VI cadence (1.0x speed).".to_owned()
                }
                NativeMotionLimitReason::LleOrCustomMicrocode => {
                    "LLE/custom microcode active; host display paced, motion stays native (1.0x)."
                        .to_owned()
                }
                NativeMotionLimitReason::Pure2dNo3dMatrices => {
                    "Pure 2D scene (no 3D matrices); host display paced, motion stays native."
                        .to_owned()
                }
                NativeMotionLimitReason::AwaitingHle3dObservation => {
                    "Host display paced; awaiting HLE 3D transform cadence (1.0x speed).".to_owned()
                }
                NativeMotionLimitReason::TargetMatchesObservedCadence {
                    target,
                    observed_hz,
                } => format!(
                    "{} matches observed {} Hz native cadence (1.0x speed).",
                    target.label(),
                    observed_hz.get()
                ),
                NativeMotionLimitReason::Hle3dReadyInterpolationInactive {
                    observed_hz,
                    active_3d_matrices,
                } => format!(
                    "Display paced (1.0x speed); HLE 3D detected ({} Hz native, {} 3D matrices), sub-frame interpolation inactive.",
                    observed_hz.get(),
                    active_3d_matrices.get()
                ),
            },
            Self::Warning(warning) => match warning {
                FrameRateCompatibilityWarning::TargetBelowObservedCadence {
                    target,
                    observed_hz,
                } => format!(
                    "{} is below observed {} Hz native cadence; 60 Hz flicker/effects may drop (game speed stays 1.0x).",
                    target.label(),
                    observed_hz.get()
                ),
                FrameRateCompatibilityWarning::CpuSkinnedVertexChurn { churn } => format!(
                    "CPU-skinned vertex churn ({}%) under static matrices; mesh deformation stays native.",
                    churn.get()
                ),
                FrameRateCompatibilityWarning::FramebufferFeedbackDetected => {
                    "Framebuffer feedback detected; holding native frames to avoid ghosting."
                        .to_owned()
                }
                FrameRateCompatibilityWarning::UnstableTransformCorrespondence => {
                    "Frequent camera cuts or low matrix correspondence; falling back to native frames."
                        .to_owned()
                }
            },
        }
    }
}

/// Identity, staged image, and timing for the field being presented.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HudReadout {
    /// `(label, value)` identity rows.
    pub identity: [(&'static str, String); 2],
    /// Live timing line, or `None` before the first heartbeat window has
    /// enough samples. Shown as "measuring…" rather than a fabricated zero.
    pub live: Option<String>,
    pub geometry: String,
    pub camera: String,
    /// Concise live frame-rate target & automatic compatibility status
    /// (e.g. `Native`, `120 Hz / Supported`, `30 Hz / Warning`).
    pub frame_rate: String,
    pub profile: Option<&'static str>,
    pub geometry_supported: bool,
    pub scale_shortcut: bool,
    /// True when the renderer is a silent fallback, so the panel carries the
    /// alarm colour rather than only the text.
    pub alarm: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum StickCalibration {
    #[default]
    Hidden,
    Idle {
        suggest: bool,
        saved: bool,
        failed: bool,
        centered: bool,
    },
    Measuring {
        ready: bool,
    },
}

/// Immutable input state shown in the Input settings tab.
#[derive(Debug, Clone, Default)]
pub struct InputSnapshot<'a> {
    pub active_pad_name: Option<&'a str>,
    pub raw_stick: (f32, f32),
    pub calibration: StickCalibration,
    pub deadzone: f32,
    /// Formatted keyboard binding labels indexed by [`StickDir::index`].
    pub key_stick_labels: [Option<String>; 4],
    /// Formatted keyboard binding labels indexed by [`N64Button::index`].
    pub key_button_labels: [Option<String>; 14],
    /// Formatted gamepad binding labels indexed by [`N64Button::index`].
    pub pad_button_labels: [Option<String>; 14],
    /// Rich Comp B + Comp C Controls Inspector snapshot when supplied by the
    /// host; falls back to synthesizing one from the legacy fields above.
    pub inspector: Option<crate::controls::ControlsInspectorSnapshot<'a>>,
}

/// Immutable video state shown in the Video settings tab and interactive HUD.
#[derive(Debug, Clone, Copy)]
pub struct VideoSnapshot<'a> {
    pub hud_visible: bool,
    pub input_visualizer_visible: bool,
    pub widescreen_profile_id: Option<&'a str>,
    pub widescreen_enabled: bool,
    pub camera_aspect: CameraAspect,
    /// What a 3D resolution choice is saved under.
    pub resolution_id: Option<&'a str>,
    pub geometry_supported: bool,
    pub game_resolution: RenderResolution,
    pub upscale_style: UpscaleStyle,
    pub sprite_filter: SpriteFilter,
    pub msaa: MsaaMode,
    pub anti_aliasing: AntiAliasing,
    pub vi_deblur: bool,
    pub crt_mode: CrtMode,
    pub display_filter: DisplayFilter,
    pub integer_scale: bool,
    pub hdr_mode: HdrMode,
    /// True when the active presentation surface actually negotiated HDR.
    pub hdr_active: bool,
    pub remaster_lighting: RemasterLightingMode,
    /// True when the host window presenter drives live runtime frame-rate
    /// pacing (`Native`, `30 Hz`, `60 Hz`, `120 Hz`).
    pub interpolation_supported: bool,
    pub frame_rate_target: FrameRateTarget,
    /// Automatic runtime frame-rate compatibility diagnostic derived from
    /// observed VI cadence and active graphics pipeline state.
    pub frame_rate_compatibility: FrameRateCompatibility,
    /// Explicit opt-in guarded 3D motion interpolation policy (default `Off`).
    pub motion_interpolation: MotionInterpolation,
    /// True ONLY after a real interior (`0 < alpha < 1`) subframe has been submitted.
    pub motion_active: bool,
    /// Truthful reason why guarded 3D motion is currently inactive or suspended.
    pub motion_inactive_reason: Option<&'a str>,
    /// Editable overscan crop (the persisted value, ignoring any one-shot CLI override).
    pub overscan: u32,
    pub zoom_fill: bool,
}

impl Default for VideoSnapshot<'_> {
    fn default() -> Self {
        Self {
            hud_visible: false,
            input_visualizer_visible: false,
            widescreen_profile_id: None,
            resolution_id: None,
            widescreen_enabled: false,
            camera_aspect: CameraAspect::Original,
            geometry_supported: false,
            game_resolution: RenderResolution::Native,
            upscale_style: UpscaleStyle::CrispHd,
            sprite_filter: SpriteFilter::EdgeSmooth,
            msaa: MsaaMode::X4,
            anti_aliasing: AntiAliasing::Off,
            vi_deblur: false,
            crt_mode: CrtMode::Off,
            display_filter: DisplayFilter::Sharp,
            integer_scale: false,
            hdr_mode: HdrMode::Off,
            hdr_active: false,
            remaster_lighting: RemasterLightingMode::Off,
            interpolation_supported: false,
            frame_rate_target: FrameRateTarget::Native,
            frame_rate_compatibility: FrameRateCompatibility::default(),
            motion_interpolation: MotionInterpolation::Off,
            motion_active: false,
            motion_inactive_reason: None,
            overscan: 1,
            zoom_fill: false,
        }
    }
}

/// Edge-triggered gamepad UI navigation events (keyboard/mouse-free overlay control).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GamepadNavEvent {
    /// Hold Start+Select chord: opens or closes the settings overlay.
    ToggleOverlay,
    /// Move focus to the previous focusable control (`Shift+Tab`).
    Up,
    /// Move focus to the next focusable control (`Tab`).
    Down,
    /// Decrease focused slider or step left (`ArrowLeft`).
    Left,
    /// Increase focused slider or step right (`ArrowRight`).
    Right,
    /// Activate focused button/checkbox/choice (`Space` / `Enter`).
    Activate,
    /// Cancel rebind capture or close overlay (`B`).
    Back,
    /// Switch to the previous settings tab (`L1` / `LB`).
    PrevTab,
    /// Switch to the next settings tab (`R1` / `RB`).
    NextTab,
    /// Toggle focused game options popover (`West`: `X` / `Square` / `C`).
    Options,
}

/// Immutable host audio presentation state shown in the Audio settings tab.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioSnapshot<'a> {
    pub master_volume: f32,
    /// Volume (`0.0..=1.0`) for active Presentation-only custom soundtrack tracks.
    pub music_volume: f32,
    /// Volume (`0.0..=1.0`) for guest SFX / AI DMA audio.
    pub sfx_volume: f32,
    pub muted: bool,
    pub mute_on_unfocus: bool,
    pub limiter_enabled: bool,
    /// Whether Presentation-only custom audio packs (OGG/FLAC/WAV) are enabled.
    pub custom_audio_pack_enabled: bool,
    /// Number of custom tracks indexed for the active ROM.
    pub audio_pack_tracks_indexed: usize,
    /// Currently playing custom track ID, if any.
    pub active_music_track: Option<&'a str>,
    /// Count of successful automatic host audio device-loss recoveries.
    pub device_recovery_count: u64,
}

impl Default for AudioSnapshot<'_> {
    fn default() -> Self {
        Self {
            master_volume: 1.0,
            music_volume: 1.0,
            sfx_volume: 1.0,
            muted: false,
            mute_on_unfocus: false,
            limiter_enabled: false,
            custom_audio_pack_enabled: true,
            audio_pack_tracks_indexed: 0,
            active_music_track: None,
            device_recovery_count: 0,
        }
    }
}

/// Netplay transport mode shown in the Netplay Host/Join tab.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NetplayMode {
    #[default]
    RelayRoom,
    DirectLan,
}

/// Lifecycle state of the active netplay session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NetplayStatus {
    #[default]
    Idle,
    Hosting,
    Connecting,
    Connected,
    WaitingForPeer,
    Desynced,
    Error,
}

/// Immutable netplay lobby & live-session state shown in the Netplay tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetplaySnapshot<'a> {
    pub mode: NetplayMode,
    pub status: NetplayStatus,
    pub room_code: &'a str,
    pub direct_addr: &'a str,
    pub relay_url: &'a str,
    pub input_delay_polls: u8,
    pub rtt_ms: Option<u32>,
    pub peer_count: usize,
    pub host_owns_p1: bool,
    pub spectator_replay: bool,
    pub desync_ordinal: Option<u64>,
    pub status_detail: Option<&'a str>,
    /// True while a CLI `--netplay-*` session owns lockstep netplay: hides
    /// lobby defaults and disables all interactive overlay lobby controls.
    pub locked: bool,
}

impl Default for NetplaySnapshot<'_> {
    fn default() -> Self {
        Self {
            mode: NetplayMode::RelayRoom,
            status: NetplayStatus::Idle,
            room_code: "",
            direct_addr: "127.0.0.1:8788",
            relay_url: "ws://127.0.0.1:8787",
            input_delay_polls: 2,
            rtt_ms: None,
            peer_count: 0,
            host_owns_p1: true,
            spectator_replay: false,
            desync_ordinal: None,
            status_detail: None,
            locked: false,
        }
    }
}

/// Opt-in diagnostics and Flight Recorder state shown in the Debug tab.
///
/// Only rendered when the host explicitly enables `--debug-ui` / `[debug] ui = true`
/// and passes `Some(DebugSnapshot { .. })` in [`UiSnapshot::debug`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DebugSnapshot<'a> {
    pub active_renderer: &'a str,
    pub simulation_policy_digest_hex: Option<&'a str>,
    pub recording_active: bool,
    pub recorded_polls: u64,
    pub last_state_digest_hex: Option<&'a str>,
    pub last_export_path: Option<&'a str>,
    pub status_message: Option<&'a str>,
    /// True when Debug-mode async texture dumping is currently enabled.
    pub texture_dump_enabled: bool,
    /// Number of unique textures written to disk by the async dumper.
    pub textures_dumped: u64,
    /// Number of HD replacement textures indexed for the active ROM.
    pub texture_overrides_indexed: usize,
    /// Output directory where dumped PNG textures are saved, when configured.
    pub texture_dump_dir: Option<&'a str>,
    /// Latest read-only Rich Presence details line, when a watcher hook is active.
    pub rich_presence_details: Option<&'a str>,
    /// Latest read-only Rich Presence secondary state line, when present.
    pub rich_presence_state: Option<&'a str>,
    /// Number of active read-only RDRAM watch specifications.
    pub rdram_watchers_count: usize,
    /// Number of achievements unlocked during this session.
    pub achievements_unlocked: usize,
}

/// Local report status. The path is for display only.
#[derive(Debug, Clone, Copy, Default)]
pub enum DiagnosticStatus<'a> {
    #[default]
    Hidden,
    Ready,
    Writing,
    Saved(&'a str),
    Failed,
}

/// Read-only snapshot handed to [`crate::Overlay::run_frame`] each frame.
#[derive(Debug, Clone, Default)]
pub struct UiSnapshot<'a> {
    pub diagnostics: DiagnosticStatus<'a>,
    pub input: InputSnapshot<'a>,
    pub video: VideoSnapshot<'a>,
    pub audio: AudioSnapshot<'a>,
    pub netplay: NetplaySnapshot<'a>,
    pub hud: Option<&'a HudReadout>,
    /// Live Presentation-only N64 controller input visualizer state.
    pub input_visualizer: Option<InputVisualizerSnapshot>,
    /// Declarative title-owned settings rendered generically in the Video tab.
    pub title_settings: &'a [crate::settings::TitleSettingEntry<'a>],
    /// True when a `requires_restart` setting has been modified and a clean
    /// process relaunch is pending.
    pub restart_pending: bool,
    /// Opt-in Debug tab state. When `None`, the Debug tab is hidden and
    /// unreachable via L1/R1 gamepad navigation.
    pub debug: Option<DebugSnapshot<'a>>,
}

/// Typed player-initiated commands returned by [`crate::Overlay::run_frame`].
///
/// The UI crate never mutates config files or process globals directly; the
/// host validates, applies, and persists these commands in one place.
#[derive(Debug, Clone, PartialEq)]
pub enum UiCommand {
    ExportDiagnosticZip,
    /// Update analog deadzone. `commit` is true only when a drag ends or a
    /// non-drag click adjusts the slider, matching auto-save semantics.
    SetDeadzone {
        deadzone: f32,
        commit: bool,
    },
    RestoreInputDefaults,
    CalibrateStick,
    CancelStick,
    SaveStick,
    /// Modern Controls UX commands (Comp B + Comp C hybrid inspector).
    SelectControlPort(u8),
    SetControlScope(crate::controls::ControlScope),
    SetControllerProfile {
        port: u8,
        profile: Option<crate::controls::ControllerProfile>,
    },
    SelectControlPreset(String),
    SwapPhysicalPadButton {
        port: u8,
        physical: crate::controls::PhysicalButton,
        target: Option<N64Button>,
    },
    UseGlobalControlsForGame,
    KeepControlsForGameOnly,
    KeepControlsForEveryGame,
    UndoControlsDraft,
    SaveCustomControlPreset {
        name: String,
    },
    DuplicateControlPreset {
        source_id: String,
        new_name: String,
    },
    RenameCustomControlPreset {
        id: String,
        new_name: String,
    },
    DeleteCustomControlPreset {
        id: String,
    },
    ClearKeyBinding(BindTarget),
    ClearPadBinding(N64Button),
    SetControlPak(crate::couch::P1AccessoryChoice),
    RestartForControlPak,
    SetRumbleEnabled(bool),
    TestPortRumble {
        port: u8,
    },
    SetHudVisible(bool),
    SetInputVisualizerVisible(bool),
    SetGameCamera {
        profile_id: String,
        aspect: CameraAspect,
    },
    SetGameResolution {
        profile_id: String,
        resolution: RenderResolution,
    },
    SetUpscaleStyle(UpscaleStyle),
    SetSpriteFilter(SpriteFilter),
    SetMsaa(MsaaMode),
    SetAntiAliasing(AntiAliasing),
    SetViDeblur(bool),
    SetCrtMode(CrtMode),
    SetDisplayFilter(DisplayFilter),
    SetIntegerScale(bool),
    SetHdrMode(HdrMode),
    SetRemasterLighting(RemasterLightingMode),
    SetFrameRateTarget(FrameRateTarget),
    SetMotionInterpolation(MotionInterpolation),
    SetOverscan(u32),
    SetZoomFill(bool),
    /// Update host presentation master volume (`0.0..=1.0`); `commit` marks
    /// auto-save when drag ends or value steps cleanly.
    SetMasterVolume {
        volume: f32,
        commit: bool,
    },
    /// Update Presentation-only custom soundtrack / music volume (`0.0..=1.0`).
    SetMusicVolume {
        volume: f32,
        commit: bool,
    },
    /// Update host presentation SFX / guest audio volume (`0.0..=1.0`).
    SetSfxVolume {
        volume: f32,
        commit: bool,
    },
    SetMuted(bool),
    SetMuteOnUnfocus(bool),
    SetAudioLimiter(bool),
    /// Enable or disable Presentation-only custom audio packs (OGG/FLAC/WAV).
    SetCustomAudioPackEnabled(bool),
    /// Update one declarative title setting declared via [`crate::SettingDecl`].
    SetTitleSetting {
        key: String,
        value: crate::settings::SettingValue,
    },
    /// Flush state cleanly and relaunch the process (for `requires_restart` settings).
    RestartNow,
    /// Toggle Input Flight Recorder capture in the opt-in Debug tab.
    ToggleFlightRecording,
    /// Capture an on-demand `SimulationStateDigest` checkpoint in the Debug tab.
    CaptureStateDigest,
    /// Export the current Flight Recorder state as a bug-report bundle.
    ExportBugReportBundle,
    /// Toggle Debug-mode asynchronous texture dumping in `fn64-render-wgpu`.
    ToggleTextureDump,
    /// Netplay Host/Join tab actions.
    NetplaySetMode(NetplayMode),
    NetplaySetRoomCode(String),
    NetplaySetDirectAddr(String),
    NetplaySetRelayUrl(String),
    NetplaySetDelayPolls(u8),
    NetplaySetSpectatorReplay(bool),
    NetplayHost,
    NetplayJoin,
    NetplayDisconnect,
    NetplaySwapPortOwnership,
    NetplayExportDesyncReplay,
    CloseOverlay,
}

/// Un-quantized radial deadzone + rescale in `[-1, 1]` space, for the live
/// analog-stick scope dot.
pub fn apply_deadzone_f(x: f32, y: f32, deadzone: f32) -> (f32, f32) {
    let mag = (x * x + y * y).sqrt();
    if mag <= deadzone || mag == 0.0 || deadzone >= 1.0 {
        return (0.0, 0.0);
    }
    let scale = ((mag - deadzone) / (1.0 - deadzone)).min(1.0) / mag;
    (x * scale, y * scale)
}

pub fn geometry_readout(
    selected: Option<RenderResolution>,
    staged_scale: u32,
    width: u32,
    height: u32,
) -> String {
    let setting = selected.map_or_else(
        || "upscaling unavailable".to_owned(),
        |scale| format!("{}× selected", scale.factor()),
    );
    if staged_scale == 1 {
        format!("Native (1×) / {width}×{height} / {setting}")
    } else {
        format!("{staged_scale}× active / {width}×{height} / {setting}")
    }
}

pub fn camera_readout(field: CameraAspect, selected: Option<CameraAspect>) -> String {
    let active = match field {
        CameraAspect::Original => "4:3",
        CameraAspect::Widescreen => "16:9",
        CameraAspect::Ultrawide => "21:9",
    };
    let setting = match selected {
        None => "widescreen unavailable",
        Some(CameraAspect::Original) => "4:3 selected",
        Some(CameraAspect::Widescreen) => "16:9 selected",
        Some(CameraAspect::Ultrawide) => "21:9 selected",
    };
    format!("{active} active / {setting}")
}
