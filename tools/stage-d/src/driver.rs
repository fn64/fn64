//! Adaptive, title-agnostic controller driver.
//!
//! The driver sees only emulator-level observations per VI field: whether the
//! guest read the controller, presentation, and bucketed audio and SI activity. Every
//! threshold and button list comes from a policy file; nothing here knows a
//! title. Decisions depend only on those observations, the field number, and a
//! seeded PRNG, so a replay of the same ROM makes the same decisions.

mod recovery;
pub mod visual;
use recovery::{Recovery, Rules};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, VecDeque};

pub const POLICY_SCHEMA: &str = "fn64.stage-d.policy.v1";
pub const FIELDS_PER_SECOND: u64 = 60;

const A_MASK: u16 = 0x8000;
const B_MASK: u16 = 0x4000;
const START_MASK: u16 = 0x1000;
const DUP_MASK: u16 = 0x0800;
const DDOWN_MASK: u16 = 0x0400;
const DRIGHT_MASK: u16 = 0x0100;
const DPAD_MASK: u16 = 0x0f00;

fn default_two_u8() -> u8 {
    2
}

fn default_scene_cut_min_tiles() -> u8 {
    32
}

fn default_max_blank_menu_skip() -> u64 {
    300
}

fn default_semi_static_tile_l1() -> u16 {
    18
}

fn default_submenu_max_hashes() -> usize {
    16
}

fn default_submenu_cooldown() -> u64 {
    300
}

fn default_probe_start_window_s() -> f64 {
    20.0
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PadState {
    pub buttons: u16,
    pub stick_x: i8,
    pub stick_y: i8,
}

impl PadState {
    pub const NEUTRAL: Self = Self { buttons: 0, stick_x: 0, stick_y: 0 };
}

#[derive(Debug, PartialEq, Eq)]
pub enum PolicyError {
    Parse(String),
    Schema(String),
    UnknownButton(String),
    Invalid(&'static str),
}

impl std::fmt::Display for PolicyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Parse(e) => write!(f, "policy TOML: {e}"),
            Self::Schema(s) => write!(f, "policy schema `{s}` is not `{POLICY_SCHEMA}`"),
            Self::UnknownButton(b) => write!(f, "unknown button `{b}`"),
            Self::Invalid(why) => write!(f, "policy invalid: {why}"),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPolicy {
    schema: String,
    name: String,
    seed: u64,
    tap_fields: u64,
    release_fields: u64,
    poll_window_fields: u64,
    static_fields: u64,
    first_input_s: f64,
    menu_until_s: f64,
    nudge_initial_s: f64,
    nudge_backoff: f64,
    nudge_max_s: f64,
    menu_taps: Vec<Vec<String>>,
    #[serde(default)]
    require_neutral_poll_after_start: bool,
    #[serde(default)]
    retry_unread_menu_start: bool,
    #[serde(default)]
    retry_unread_menu_confirm: bool,
    #[serde(default = "default_two_u8")]
    max_unread_confirm_retries: u8,
    #[serde(default)]
    reset_menu_backoff_on_cut: bool,
    #[serde(default = "default_scene_cut_min_tiles")]
    scene_cut_min_tiles: u8,
    #[serde(default)]
    scene_cut_max_span_fields: u64,
    #[serde(default)]
    confirm_before_dpad: bool,
    #[serde(default)]
    confirm_before_dpad_animated: bool,
    #[serde(default)]
    confirm_pulsing_menu_before_dpad: bool,
    #[serde(default)]
    skip_blank_menu_taps: bool,
    #[serde(default = "default_max_blank_menu_skip")]
    max_blank_menu_skip_fields: u64,
    #[serde(default)]
    blank_relight_settle_fields: u64,
    #[serde(default)]
    semi_static_menu_min_tiles: u8,
    #[serde(default = "default_semi_static_tile_l1")]
    semi_static_menu_tile_l1: u16,
    #[serde(default)]
    semi_static_nudge_max_s: f64,
    wander: RawWander,
    recovery: Option<Rules>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawWander {
    hold_min_s: f64,
    hold_max_s: f64,
    stick_magnitude: i8,
    directions: u32,
    buttons: Vec<Vec<String>>,
    waiting_taps: Vec<Vec<String>>,
    #[serde(default)]
    nudge_every_s: Option<f64>,
    #[serde(default)]
    nudge_taps: Option<Vec<Vec<String>>>,
    #[serde(default)]
    reset_waiting_on_motion_fields: u64,
    #[serde(default)]
    submenu_escape_window_fields: usize,
    #[serde(default = "default_submenu_max_hashes")]
    submenu_escape_max_hashes: usize,
    #[serde(default = "default_submenu_cooldown")]
    submenu_escape_cooldown_fields: u64,
    #[serde(default)]
    early_probe_start_s: Vec<f64>,
    #[serde(default = "default_probe_start_window_s")]
    early_probe_start_window_s: f64,
}

#[derive(Clone, Debug)]
pub struct Policy {
    pub name: String,
    pub sha256_hex: String,
    seed: u64,
    tap_fields: u64,
    release_fields: u64,
    poll_window_fields: u64,
    static_fields: u64,
    first_input_field: u64,
    menu_until_field: u64,
    nudge_initial_fields: u64,
    nudge_backoff: f64,
    nudge_max_fields: u64,
    menu_taps: Vec<u16>,
    require_neutral_poll_after_start: bool,
    retry_unread_menu_start: bool,
    retry_unread_menu_confirm: bool,
    max_unread_confirm_retries: u8,
    reset_menu_backoff_on_cut: bool,
    scene_cut_min_tiles: u8,
    scene_cut_max_span_fields: u64,
    confirm_before_dpad: bool,
    confirm_before_dpad_animated: bool,
    confirm_pulsing_menu_before_dpad: bool,
    skip_blank_menu_taps: bool,
    max_blank_menu_skip_fields: u64,
    blank_relight_settle_fields: u64,
    semi_static_menu_min_tiles: u8,
    semi_static_menu_tile_l1: u16,
    semi_static_nudge_max_fields: u64,
    wander_hold_min: u64,
    wander_hold_max: u64,
    stick_magnitude: i8,
    directions: u32,
    wander_buttons: Vec<u16>,
    waiting_taps: Vec<u16>,
    wander_nudge_fields: Option<u64>,
    wander_nudge_taps: Vec<u16>,
    reset_waiting_on_motion_fields: u64,
    submenu_escape_window_fields: usize,
    submenu_escape_max_hashes: usize,
    submenu_escape_cooldown_fields: u64,
    early_probe_start_fields: Vec<u64>,
    early_probe_start_window_fields: u64,
    recovery: Option<Rules>,
}

pub fn button_mask(name: &str) -> Result<u16, PolicyError> {
    Ok(match name {
        "A" => 0x8000,
        "B" => 0x4000,
        "Z" => 0x2000,
        "START" => 0x1000,
        "DUP" => 0x0800,
        "DDOWN" => 0x0400,
        "DLEFT" => 0x0200,
        "DRIGHT" => 0x0100,
        "L" => 0x0020,
        "R" => 0x0010,
        "CUP" => 0x0008,
        "CDOWN" => 0x0004,
        "CLEFT" => 0x0002,
        "CRIGHT" => 0x0001,
        other => return Err(PolicyError::UnknownButton(other.to_string())),
    })
}

fn masks(groups: &[Vec<String>]) -> Result<Vec<u16>, PolicyError> {
    groups
        .iter()
        .map(|g| g.iter().try_fold(0u16, |m, b| Ok(m | button_mask(b)?)))
        .collect()
}

fn secs(s: f64, what: &'static str) -> Result<u64, PolicyError> {
    if !s.is_finite() || s < 0.0 {
        return Err(PolicyError::Invalid(what));
    }
    Ok((s * FIELDS_PER_SECOND as f64).round() as u64)
}

impl Policy {
    pub fn attach_declared_pak(&self) -> bool {
        self.recovery.as_ref().is_some_and(|rules| rules.attach_declared_pak)
    }

    pub fn parse(text: &str) -> Result<Self, PolicyError> {
        let raw: RawPolicy = toml::from_str(text).map_err(|e| PolicyError::Parse(e.to_string()))?;
        if raw.schema != POLICY_SCHEMA {
            return Err(PolicyError::Schema(raw.schema));
        }
        if let Some(rules) = &raw.recovery {
            rules.validate(raw.release_fields, raw.tap_fields)?;
        }
        if raw.confirm_before_dpad_animated && !raw.confirm_before_dpad {
            return Err(PolicyError::Invalid(
                "confirm_before_dpad_animated requires confirm_before_dpad",
            ));
        }
        if raw.retry_unread_menu_confirm && raw.max_unread_confirm_retries == 0 {
            return Err(PolicyError::Invalid(
                "max_unread_confirm_retries must be > 0 when retry_unread_menu_confirm is enabled",
            ));
        }
        if raw.scene_cut_min_tiles == 0 || usize::from(raw.scene_cut_min_tiles) > visual::TILE_COUNT
        {
            return Err(PolicyError::Invalid("scene_cut_min_tiles must be in 1..=48"));
        }
        if raw.scene_cut_max_span_fields > FIELDS_PER_SECOND {
            return Err(PolicyError::Invalid("scene_cut_max_span_fields must be <= 60"));
        }
        if raw.skip_blank_menu_taps && raw.max_blank_menu_skip_fields == 0 {
            return Err(PolicyError::Invalid(
                "max_blank_menu_skip_fields must be > 0 when skip_blank_menu_taps is enabled",
            ));
        }
        if usize::from(raw.semi_static_menu_min_tiles) > visual::TILE_COUNT {
            return Err(PolicyError::Invalid("semi_static_menu_min_tiles must be <= 48"));
        }
        let semi_static_nudge_max_fields =
            secs(raw.semi_static_nudge_max_s, "semi_static_nudge_max_s")?;
        if raw.semi_static_menu_min_tiles > 0 && semi_static_nudge_max_fields == 0 {
            return Err(PolicyError::Invalid(
                "semi_static_nudge_max_s must be > 0 when semi_static_menu_min_tiles is enabled",
            ));
        }
        let menu_taps = masks(&raw.menu_taps)?;
        let waiting_taps = masks(&raw.wander.waiting_taps)?;
        let wander_buttons = masks(&raw.wander.buttons)?;
        if menu_taps.is_empty() || menu_taps.contains(&0) {
            return Err(PolicyError::Invalid("menu_taps must be non-empty and press something"));
        }
        if waiting_taps.is_empty() || waiting_taps.contains(&0) {
            return Err(PolicyError::Invalid("wander.waiting_taps must be non-empty and press something"));
        }
        if wander_buttons.is_empty() {
            return Err(PolicyError::Invalid("wander.buttons must be non-empty (use [] for stick only)"));
        }
        if raw.tap_fields == 0 || raw.release_fields == 0 || raw.poll_window_fields == 0 {
            return Err(PolicyError::Invalid("tap/release/poll windows must be at least one field"));
        }
        if raw.wander.directions == 0 || raw.wander.stick_magnitude <= 0 {
            return Err(PolicyError::Invalid("wander needs directions > 0 and stick_magnitude > 0"));
        }
        if !(raw.nudge_backoff.is_finite() && raw.nudge_backoff >= 1.0) {
            return Err(PolicyError::Invalid("nudge_backoff must be >= 1"));
        }
        let wander_hold_min = secs(raw.wander.hold_min_s, "wander.hold_min_s")?.max(1);
        let wander_hold_max = secs(raw.wander.hold_max_s, "wander.hold_max_s")?;
        if wander_hold_max < wander_hold_min {
            return Err(PolicyError::Invalid("wander.hold_max_s < hold_min_s"));
        }
        let nudge_initial_fields = secs(raw.nudge_initial_s, "nudge_initial_s")?.max(1);
        let nudge_max_fields = secs(raw.nudge_max_s, "nudge_max_s")?;
        if nudge_max_fields < nudge_initial_fields {
            return Err(PolicyError::Invalid("nudge_max_s < nudge_initial_s"));
        }
        let (wander_nudge_fields, wander_nudge_taps) =
            match (raw.wander.nudge_every_s, raw.wander.nudge_taps) {
                (None, None) => (None, Vec::new()),
                (Some(s), Some(taps)) => {
                    if !s.is_finite() || s <= 0.0 {
                        return Err(PolicyError::Invalid("wander.nudge_every_s must be > 0"));
                    }
                    let fields = secs(s, "wander.nudge_every_s")?.max(1);
                    let parsed = masks(&taps)?;
                    if parsed.is_empty() || parsed.contains(&0) {
                        return Err(PolicyError::Invalid(
                            "wander.nudge_taps must be non-empty and press something",
                        ));
                    }
                    (Some(fields), parsed)
                }
                _ => {
                    return Err(PolicyError::Invalid(
                        "wander.nudge_every_s and wander.nudge_taps must be set together",
                    ));
                }
            };
        let menu_until_field = secs(raw.menu_until_s, "menu_until_s")?;
        if raw.wander.submenu_escape_window_fields > 0
            && (raw.wander.submenu_escape_max_hashes == 0
                || raw.wander.submenu_escape_cooldown_fields == 0)
        {
            return Err(PolicyError::Invalid(
                "wander.submenu_escape_max_hashes and cooldown must be > 0 when submenu_escape_window_fields is enabled",
            ));
        }
        let mut early_probe_start_fields = raw
            .wander
            .early_probe_start_s
            .iter()
            .map(|&s| secs(s, "wander.early_probe_start_s"))
            .collect::<Result<Vec<_>, _>>()?;
        early_probe_start_fields.sort_unstable();
        early_probe_start_fields.dedup();
        if early_probe_start_fields.iter().any(|&f| f < menu_until_field) {
            return Err(PolicyError::Invalid(
                "wander.early_probe_start_s must be >= menu_until_s",
            ));
        }
        let early_probe_start_window_fields =
            secs(raw.wander.early_probe_start_window_s, "wander.early_probe_start_window_s")?;
        if !early_probe_start_fields.is_empty() && early_probe_start_window_fields == 0 {
            return Err(PolicyError::Invalid(
                "wander.early_probe_start_window_s must be > 0 when early_probe_start_s is set",
            ));
        }
        Ok(Self {
            name: raw.name,
            sha256_hex: Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect(),
            seed: raw.seed,
            recovery: raw.recovery,
            tap_fields: raw.tap_fields,
            release_fields: raw.release_fields,
            poll_window_fields: raw.poll_window_fields,
            static_fields: raw.static_fields,
            first_input_field: secs(raw.first_input_s, "first_input_s")?,
            menu_until_field,
            nudge_initial_fields,
            nudge_backoff: raw.nudge_backoff,
            nudge_max_fields,
            menu_taps,
            require_neutral_poll_after_start: raw.require_neutral_poll_after_start,
            retry_unread_menu_start: raw.retry_unread_menu_start,
            retry_unread_menu_confirm: raw.retry_unread_menu_confirm,
            max_unread_confirm_retries: raw.max_unread_confirm_retries,
            reset_menu_backoff_on_cut: raw.reset_menu_backoff_on_cut,
            scene_cut_min_tiles: raw.scene_cut_min_tiles,
            scene_cut_max_span_fields: raw.scene_cut_max_span_fields,
            confirm_before_dpad: raw.confirm_before_dpad,
            confirm_before_dpad_animated: raw.confirm_before_dpad_animated,
            confirm_pulsing_menu_before_dpad: raw.confirm_pulsing_menu_before_dpad,
            skip_blank_menu_taps: raw.skip_blank_menu_taps,
            max_blank_menu_skip_fields: raw.max_blank_menu_skip_fields,
            blank_relight_settle_fields: raw.blank_relight_settle_fields,
            semi_static_menu_min_tiles: raw.semi_static_menu_min_tiles,
            semi_static_menu_tile_l1: raw.semi_static_menu_tile_l1,
            semi_static_nudge_max_fields,
            wander_hold_min,
            wander_hold_max,
            stick_magnitude: raw.wander.stick_magnitude,
            directions: raw.wander.directions,
            wander_buttons,
            waiting_taps,
            wander_nudge_fields,
            wander_nudge_taps,
            reset_waiting_on_motion_fields: raw.wander.reset_waiting_on_motion_fields,
            submenu_escape_window_fields: raw.wander.submenu_escape_window_fields,
            submenu_escape_max_hashes: raw.wander.submenu_escape_max_hashes,
            submenu_escape_cooldown_fields: raw.wander.submenu_escape_cooldown_fields,
            early_probe_start_fields,
            early_probe_start_window_fields,
        })
    }
}

/// What the emulator showed during one completed VI field.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FieldObservation {
    pub polled: bool,
    pub frame_changed: bool,
    pub lit_hash: Option<u64>,
    pub visual: Option<visual::FrameVisualSummary>,
    pub audible: bool,
    pub si_total: Option<u64>,
    pub audio_nonzero_total: Option<u64>,
    pub ai_buffers_total: Option<u64>,
}

/// Why the driver started a hold; recorded so a reader can audit decisions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// Polling with a static frame: the classic "press start" wait.
    Waiting,
    /// Polling while the frame animates: tap on a backed-off timer.
    Nudge,
    /// Wander phase exploration.
    Wander,
    Prompt,
    EarlyStart,
    MenuExit,
    ConfirmSelection,
    Shoulder,
    Resume,
    AudioResume,
    Skip,
    CutsceneSkip,
    AttractFollowUp,
    /// A `--pad-from` reader's press.
    #[allow(dead_code)] // as below
    Recipe,
    /// A run of equal rows in a `--field-scripts` script.
    #[allow(dead_code)] // examples/compare_inputs compiles this module without the script player
    Script,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hold {
    pub from_field: u64,
    pub to_field: u64,
    pub pad: PadState,
    pub reason: Reason,
}

/// splitmix64: tiny, portable, and fully determined by the seed.
#[derive(Clone, Debug)]
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

struct PulsingAProbe {
    pre_hashes: BTreeSet<u64>,
    pre_visual: visual::FrameVisualSummary,
    check_from: u64,
    check_until: u64,
    saw_change: bool,
}

struct PulsingMenuWatch {
    cut_field: u64,
    cut_visual: visual::FrameVisualSummary,
    recent_hashes: VecDeque<u64>,
    a_probe: Option<PulsingAProbe>,
    replace_next_dright: bool,
}

struct PendingWanderStartCut {
    pre_visual: visual::FrameVisualSummary,
    check_from: u64,
    check_until: u64,
    saw_blank: bool,
}

#[derive(Clone, Copy)]
struct ConfirmVisualWatch {
    pre_visual: visual::FrameVisualSummary,
    pre_visual_field: u64,
    span_start: u64,
    saw_abrupt_cut: bool,
}

fn update_abrupt_cut_watch(
    watch: &mut ConfirmVisualWatch,
    field: u64,
    cur_v: visual::FrameVisualSummary,
    window: &VecDeque<Option<visual::FrameVisualSummary>>,
    max_span: u64,
    min_tiles: u8,
) {
    if watch.saw_abrupt_cut || field < watch.span_start {
        return;
    }
    // Clamp lookback to `span_start - 1` so pre-tap cuts never leak in, while still
    // catching abrupt cuts anywhere during the tap or release window (e.g. tap+8).
    // Never compare across a span wider than `max_span` when a window slot is missing.
    let lookback = field
        .saturating_sub(watch.span_start)
        .saturating_add(1)
        .min(max_span) as usize;
    let start_idx = window.len().saturating_sub(lookback);
    let ref_v = window
        .range(start_idx..)
        .copied()
        .flatten()
        .next()
        .or_else(|| {
            (field.saturating_sub(watch.pre_visual_field) <= max_span).then_some(watch.pre_visual)
        });
    if let Some(ref_v) = ref_v {
        if visual::scene_cut_tiles(&ref_v, &cur_v, visual::SCENE_CUT_TILE_L1) >= min_tiles {
            watch.saw_abrupt_cut = true;
        }
    }
}

pub struct Driver {
    policy: Policy,
    recovery: Option<Recovery>,
    rng: Rng,
    current: Option<Hold>,
    /// First field a new hold may start (after the release gap).
    next_free: u64,
    last_poll: Option<u64>,
    static_since: u64,
    last_hold_start: Option<u64>,
    nudge_interval: u64,
    prev_nudge_interval: u64,
    menu_cursor: usize,
    waiting_cursor: usize,
    last_wander_nudge: Option<u64>,
    wander_nudge_cursor: usize,
    current_hold_read: bool,
    awaiting_neutral_poll: bool,
    last_lit_hash: Option<u64>,
    last_visual: Option<visual::FrameVisualSummary>,
    last_visual_field: u64,
    menu_static_hash: Option<u64>,
    menu_static_run: u64,
    pending_confirm_hash: Option<u64>,
    pre_confirm_hash: Option<u64>,
    confirm_check_from: u64,
    confirm_seen_other_lit: bool,
    consecutive_unread_retries: u8,
    menu_blank_run: u64,
    menu_lit_run: u64,
    had_recent_menu_blank: bool,
    menu_visual_window: VecDeque<Option<visual::FrameVisualSummary>>,
    menu_unpolled_run: u64,
    pending_poll_gap_cut: bool,
    pending_confirm_visual: Option<ConfirmVisualWatch>,
    pre_confirm_visual: Option<ConfirmVisualWatch>,
    confirm_visual_check_from: u64,
    confirm_visual_check_until: u64,
    post_cut_confirm_armed: bool,
    pending_wander_start_visual: Option<visual::FrameVisualSummary>,
    pending_wander_start_cut: Option<PendingWanderStartCut>,
    pulsing_watch: Option<PulsingMenuWatch>,
    wander_motion_fields: u64,
    wander_motion_changes: u64,
    submenu_window: VecDeque<(bool, Option<u64>)>,
    last_submenu_escape: Option<u64>,
    next_probe_start_idx: usize,
}

impl Driver {
    pub fn new(mut policy: Policy) -> Self {
        let poll_window = policy.poll_window_fields;
        let nudge_initial = policy.nudge_initial_fields;
        Self {
            recovery: policy.recovery.take().map(|r| Recovery::new(r, poll_window)),
            rng: Rng(policy.seed),
            nudge_interval: nudge_initial,
            prev_nudge_interval: nudge_initial,
            policy,
            current: None,
            next_free: 0,
            last_poll: None,
            static_since: 0,
            last_hold_start: None,
            menu_cursor: 0,
            waiting_cursor: 0,
            last_wander_nudge: None,
            wander_nudge_cursor: 0,
            current_hold_read: false,
            awaiting_neutral_poll: false,
            last_lit_hash: None,
            last_visual: None,
            last_visual_field: 0,
            menu_static_hash: None,
            menu_static_run: 0,
            pending_confirm_hash: None,
            pre_confirm_hash: None,
            confirm_check_from: 0,
            confirm_seen_other_lit: false,
            consecutive_unread_retries: 0,
            menu_blank_run: 0,
            menu_lit_run: 0,
            had_recent_menu_blank: false,
            menu_visual_window: VecDeque::new(),
            menu_unpolled_run: 0,
            pending_poll_gap_cut: false,
            pending_confirm_visual: None,
            pre_confirm_visual: None,
            confirm_visual_check_from: 0,
            confirm_visual_check_until: 0,
            post_cut_confirm_armed: false,
            pending_wander_start_visual: None,
            pending_wander_start_cut: None,
            pulsing_watch: None,
            wander_motion_fields: 0,
            wander_motion_changes: 0,
            submenu_window: VecDeque::new(),
            last_submenu_escape: None,
            next_probe_start_idx: 0,
        }
    }

    fn arm_post_cut_menu_reset(&mut self) {
        self.nudge_interval = self.policy.nudge_initial_fields;
        self.prev_nudge_interval = self.policy.nudge_initial_fields;
        self.post_cut_confirm_armed = true;
    }

    /// Fold in what happened during `field`.
    pub fn observe(&mut self, field: u64, obs: FieldObservation) {
        if let Some(recovery) = &mut self.recovery {
            recovery.observe(field, obs, self.current, self.policy.menu_until_field);
        }
        let prev_unpolled = self.menu_unpolled_run;
        if obs.polled {
            self.last_poll = Some(field);
            self.menu_unpolled_run = 0;
            if self.current.is_some() {
                self.current_hold_read = true;
            } else {
                self.awaiting_neutral_poll = false;
            }
        } else {
            self.menu_unpolled_run = self.menu_unpolled_run.saturating_add(1);
        }
        if obs.frame_changed {
            self.static_since = field + 1;
        }
        let prev_blank = self.menu_blank_run;
        if obs.lit_hash.is_none() {
            self.menu_blank_run = self.menu_blank_run.saturating_add(1);
            self.menu_lit_run = 0;
            if self.menu_blank_run >= 15 && field < self.policy.menu_until_field {
                self.had_recent_menu_blank = true;
            }
        } else {
            self.menu_blank_run = 0;
            self.menu_lit_run = self.menu_lit_run.saturating_add(1);
        }
        self.last_lit_hash = obs.lit_hash;
        if let Some(v) = obs.visual {
            self.last_visual = Some(v);
            self.last_visual_field = field;
        }
        if self.policy.reset_menu_backoff_on_cut
            && self.policy.scene_cut_max_span_fields > 0
            && field < self.policy.menu_until_field
        {
            if let Some(cur_v) = obs.visual {
                let max_span = self.policy.scene_cut_max_span_fields;
                let min_tiles = self.policy.scene_cut_min_tiles;
                if let Some(w) = &mut self.pending_confirm_visual {
                    update_abrupt_cut_watch(
                        w,
                        field,
                        cur_v,
                        &self.menu_visual_window,
                        max_span,
                        min_tiles,
                    );
                }
                if let Some(w) = &mut self.pre_confirm_visual {
                    if field <= self.confirm_visual_check_until {
                        update_abrupt_cut_watch(
                            w,
                            field,
                            cur_v,
                            &self.menu_visual_window,
                            max_span,
                            min_tiles,
                        );
                    }
                }
            }
        }
        if self.policy.semi_static_menu_min_tiles > 0 || self.policy.scene_cut_max_span_fields > 0 {
            if field < self.policy.menu_until_field {
                if self.menu_visual_window.len() == FIELDS_PER_SECOND as usize {
                    self.menu_visual_window.pop_front();
                }
                self.menu_visual_window.push_back(obs.visual);
            } else if !self.menu_visual_window.is_empty() {
                self.menu_visual_window.clear();
            }
        }
        match obs.lit_hash {
            Some(hash) if Some(hash) == self.menu_static_hash => {
                self.menu_static_run = self.menu_static_run.saturating_add(1);
            }
            Some(hash) => {
                self.menu_static_hash = Some(hash);
                self.menu_static_run = 1;
            }
            None => {
                self.menu_static_hash = None;
                self.menu_static_run = 0;
            }
        }
        if let Some(pre) = self.pre_confirm_hash {
            if field >= self.confirm_check_from {
                if let Some(hash) = obs.lit_hash {
                    if hash == pre {
                        self.pre_confirm_hash = None;
                        self.confirm_seen_other_lit = false;
                    } else {
                        self.confirm_seen_other_lit = true;
                    }
                }
            }
        }
        if self.policy.reset_menu_backoff_on_cut && field < self.policy.menu_until_field {
            if obs.polled && prev_unpolled >= 60 && self.last_hold_start.is_some() {
                self.pending_poll_gap_cut = true;
            }
            if obs.lit_hash.is_some()
                && self.last_hold_start.is_some()
                && (prev_blank >= 30 || self.pending_poll_gap_cut)
            {
                self.pending_poll_gap_cut = false;
                self.pre_confirm_visual = None;
                self.arm_post_cut_menu_reset();
            } else if let Some(watch) = self.pre_confirm_visual {
                if field > self.confirm_visual_check_until {
                    self.pre_confirm_visual = None;
                } else if field >= self.confirm_visual_check_from {
                    let triggered = if self.policy.scene_cut_max_span_fields > 0 {
                        watch.saw_abrupt_cut
                    } else {
                        obs.visual.is_some_and(|cur_v| {
                            visual::scene_cut_tiles(
                                &watch.pre_visual,
                                &cur_v,
                                visual::SCENE_CUT_TILE_L1,
                            ) >= self.policy.scene_cut_min_tiles
                        })
                    };
                    if triggered {
                        self.pre_confirm_visual = None;
                        self.arm_post_cut_menu_reset();
                    }
                }
            }
        }
        if self.policy.confirm_pulsing_menu_before_dpad {
            if let Some(mut cut_watch) = self.pending_wander_start_cut.take() {
                if obs.lit_hash.is_none() {
                    cut_watch.saw_blank = true;
                }
                if field <= cut_watch.check_until {
                    let triggered = field >= cut_watch.check_from
                        && obs.lit_hash.is_some()
                        && obs.visual.is_some_and(|cur_v| {
                            cut_watch.saw_blank
                                || visual::scene_cut_tiles(
                                    &cut_watch.pre_visual,
                                    &cur_v,
                                    visual::SCENE_CUT_TILE_L1,
                                ) >= self.policy.scene_cut_min_tiles
                        });
                    if triggered {
                        let cur_v = obs.visual.expect("checked above");
                        self.pulsing_watch = Some(PulsingMenuWatch {
                            cut_field: field,
                            cut_visual: cur_v,
                            recent_hashes: obs.lit_hash.into_iter().collect(),
                            a_probe: None,
                            replace_next_dright: false,
                        });
                    } else {
                        self.pending_wander_start_cut = Some(cut_watch);
                    }
                }
            }
            let mut clear_pulsing = false;
            if let Some(pw) = &mut self.pulsing_watch {
                if let Some(h) = obs.lit_hash {
                    if pw.recent_hashes.len() == 90 {
                        pw.recent_hashes.pop_front();
                    }
                    pw.recent_hashes.push_back(h);
                }
                if let Some(cur_v) = obs.visual {
                    if visual::scene_cut_tiles(&pw.cut_visual, &cur_v, visual::SCENE_CUT_TILE_L1)
                        >= 24
                    {
                        clear_pulsing = true;
                    }
                }
                if !clear_pulsing {
                    if let Some(probe) = &mut pw.a_probe {
                        if field >= probe.check_from && field <= probe.check_until {
                            if obs.lit_hash.is_none() {
                                probe.saw_change = true;
                            } else if let Some(cur_v) = obs.visual {
                                let new_hash = obs
                                    .lit_hash
                                    .is_some_and(|h| !probe.pre_hashes.contains(&h));
                                let changed = visual::changed_tile_count(
                                    &probe.pre_visual,
                                    &cur_v,
                                    visual::STATIC_TILE_MAX_L1,
                                );
                                if new_hash && changed > 1 {
                                    probe.saw_change = true;
                                }
                            } else {
                                probe.saw_change = true;
                            }
                        }
                        if field >= probe.check_until {
                            if !probe.saw_change {
                                pw.replace_next_dright = true;
                            }
                            pw.a_probe = None;
                        }
                    }
                }
            }
            if clear_pulsing {
                self.pulsing_watch = None;
            }
        }
        if field >= self.policy.menu_until_field {
            if self.policy.reset_waiting_on_motion_fields > 0 {
                if obs.frame_changed {
                    self.wander_motion_changes = self.wander_motion_changes.saturating_add(1);
                }
                if !self.waiting(field) {
                    self.wander_motion_fields = self.wander_motion_fields.saturating_add(1);
                }
                if self.wander_motion_fields >= self.policy.reset_waiting_on_motion_fields
                    && self.wander_motion_changes >= 10
                {
                    self.waiting_cursor = 0;
                }
            }
            if self.policy.submenu_escape_window_fields > 0 {
                if self.submenu_window.len() == self.policy.submenu_escape_window_fields {
                    self.submenu_window.pop_front();
                }
                self.submenu_window.push_back((obs.polled, obs.lit_hash));
            }
        }
    }

    fn in_low_entropy_submenu(&self, field: u64) -> bool {
        let win = self.policy.submenu_escape_window_fields;
        if win == 0 || self.submenu_window.len() < win {
            return false;
        }
        if self.last_submenu_escape.is_some_and(|last| {
            field.saturating_sub(last) < self.policy.submenu_escape_cooldown_fields
        }) {
            return false;
        }
        let mut polled = 0usize;
        let mut lit = 0usize;
        let mut unique = BTreeSet::new();
        for &(was_polled, hash) in &self.submenu_window {
            if was_polled {
                polled += 1;
            }
            if let Some(h) = hash {
                lit += 1;
                unique.insert(h);
                if unique.len() > self.policy.submenu_escape_max_hashes {
                    return false;
                }
            }
        }
        polled * 2 >= win && lit * 4 >= win * 3 && !unique.is_empty()
    }

    fn polling(&self, field: u64) -> bool {
        self.last_poll
            .is_some_and(|p| field.saturating_sub(p) <= self.policy.poll_window_fields)
    }

    fn waiting(&self, field: u64) -> bool {
        self.polling(field) && field.saturating_sub(self.static_since) >= self.policy.static_fields
    }

    fn start(&mut self, field: u64, len: u64, pad: PadState, reason: Reason) -> Hold {
        let hold = Hold { from_field: field, to_field: field + len, pad, reason };
        self.current = Some(hold);
        self.current_hold_read = false;
        self.pending_confirm_hash = None;
        self.pre_confirm_hash = None;
        self.confirm_seen_other_lit = false;
        self.pending_confirm_visual = None;
        self.pending_wander_start_visual = None;
        if self.policy.confirm_pulsing_menu_before_dpad
            && field >= self.policy.menu_until_field
            && pad.buttons == START_MASK
            && !self
                .recovery
                .as_ref()
                .is_some_and(Recovery::harmful_start_latched)
        {
            self.pending_wander_start_visual = self.last_visual;
        }
        self.last_hold_start = Some(field);
        // A wait or wander hold restarts the static clock so the same still
        // frame does not trigger back-to-back taps.
        self.static_since = field;
        hold
    }

    fn tap(&mut self, field: u64, buttons: u16, reason: Reason) -> Hold {
        let pad = PadState { buttons, ..PadState::NEUTRAL };
        self.start(field, self.policy.tap_fields, pad, reason)
    }

    /// The pad for `field`, plus the hold it starts if a new one begins here.
    pub fn pad_for(&mut self, field: u64) -> (PadState, Option<Hold>) {
        if let Some(h) = self.current {
            if field < h.to_field {
                return (h.pad, None);
            }
            self.current = None;
            self.next_free = h.to_field + self.policy.release_fields;
            let was_read = self.current_hold_read;
            self.current_hold_read = false;
            if self.policy.require_neutral_poll_after_start
                && was_read
                && (h.pad.buttons & START_MASK) != 0
            {
                self.awaiting_neutral_poll = true;
            }
            if self.policy.retry_unread_menu_confirm {
                if was_read {
                    self.consecutive_unread_retries = 0;
                    if h.from_field < self.policy.menu_until_field
                        && (h.pad.buttons == START_MASK || h.pad.buttons == A_MASK)
                    {
                        self.post_cut_confirm_armed = false;
                    }
                } else if h.from_field < self.policy.menu_until_field
                    && matches!(h.reason, Reason::Waiting | Reason::Nudge)
                    && (h.pad.buttons == START_MASK || h.pad.buttons == A_MASK)
                    && self.consecutive_unread_retries < self.policy.max_unread_confirm_retries
                {
                    self.menu_cursor = self.menu_cursor.saturating_sub(1);
                    self.nudge_interval = self.prev_nudge_interval;
                    self.consecutive_unread_retries += 1;
                } else {
                    self.consecutive_unread_retries = 0;
                }
            } else if self.policy.retry_unread_menu_start
                && !was_read
                && h.from_field < self.policy.menu_until_field
                && matches!(h.reason, Reason::Waiting | Reason::Nudge)
                && h.pad.buttons == START_MASK
            {
                self.menu_cursor = self.menu_cursor.saturating_sub(1);
                self.nudge_interval = self.prev_nudge_interval;
            }
            if was_read {
                if let Some(hash) = self.pending_confirm_hash.take() {
                    self.pre_confirm_hash = Some(hash);
                    self.confirm_check_from = h.to_field + self.policy.release_fields;
                    self.confirm_seen_other_lit = false;
                }
                if let Some(vis) = self.pending_confirm_visual.take() {
                    self.pre_confirm_visual = Some(vis);
                    self.confirm_visual_check_from = h.to_field + self.policy.release_fields;
                    self.confirm_visual_check_until = h.to_field + 90;
                }
                if let Some(vis) = self.pending_wander_start_visual.take() {
                    self.pending_wander_start_cut = Some(PendingWanderStartCut {
                        pre_visual: vis,
                        check_from: h.from_field + 4,
                        check_until: h.to_field + 60,
                        saw_blank: false,
                    });
                }
            } else {
                self.pending_confirm_hash = None;
                self.pending_confirm_visual = None;
                self.pending_wander_start_visual = None;
                if let Some(pw) = &mut self.pulsing_watch {
                    if h.pad.buttons == A_MASK && h.reason == Reason::Nudge {
                        pw.a_probe = None;
                    }
                }
            }
        }
        if field < self.next_free
            || field < self.policy.first_input_field
            || !self.polling(field)
            || self.awaiting_neutral_poll
        {
            return (PadState::NEUTRAL, None);
        }
        if let Some(recovery) = &mut self.recovery {
            match recovery.action(field, self.policy.tap_fields) {
                recovery::Action::Tap(buttons, reason) => {
                    let hold = self.tap(field, buttons, reason);
                    return (hold.pad, Some(hold));
                }
                recovery::Action::Wait => return (PadState::NEUTRAL, None),
                recovery::Action::Explore => {}
            }
        }
        let p = &self.policy;
        let since_last = self.last_hold_start.map_or(u64::MAX, |s| field - s);
        if !p.early_probe_start_fields.is_empty() {
            // Expire any probe-start target whose window has already elapsed so a
            // polling gap across [target, target + window) never fires a stale START later.
            while p
                .early_probe_start_fields
                .get(self.next_probe_start_idx)
                .is_some_and(|&target| field >= target.saturating_add(p.early_probe_start_window_fields))
            {
                self.next_probe_start_idx += 1;
            }
        }
        let hold = if field < p.menu_until_field {
            let blank_suppressed = p.skip_blank_menu_taps
                && self.last_lit_hash.is_none()
                && self.menu_blank_run < p.max_blank_menu_skip_fields;
            let relight_settling = if p.skip_blank_menu_taps && self.had_recent_menu_blank {
                if self.last_lit_hash.is_some()
                    && self.menu_lit_run >= p.blank_relight_settle_fields
                {
                    self.had_recent_menu_blank = false;
                    false
                } else {
                    self.last_lit_hash.is_some()
                }
            } else {
                false
            };
            let is_waiting = self.waiting(field);
            let is_semi_static_menu = p.semi_static_menu_min_tiles > 0
                && p.semi_static_nudge_max_fields > 0
                && self.menu_visual_window.len() == FIELDS_PER_SECOND as usize
                && self
                    .last_visual
                    .zip(self.menu_visual_window.front().copied().flatten())
                    .is_some_and(|(cur_v, old_v)| {
                        visual::static_tiles(&old_v, &cur_v, p.semi_static_menu_tile_l1)
                            >= p.semi_static_menu_min_tiles
                    });
            let effective_nudge = if is_semi_static_menu {
                self.nudge_interval.min(p.semi_static_nudge_max_fields)
            } else {
                self.nudge_interval
            };
            if !blank_suppressed && !relight_settling && (is_waiting || since_last >= effective_nudge)
            {
                let mut b = p.menu_taps[self.menu_cursor % p.menu_taps.len()];
                let withhold_dpad_hash = p.confirm_before_dpad
                    && (b & DPAD_MASK) != 0
                    && self.pre_confirm_hash.is_some()
                    && self.confirm_seen_other_lit
                    && self.last_lit_hash.is_some()
                    && (p.confirm_before_dpad_animated
                        || (is_waiting && self.menu_static_run >= p.static_fields));
                let withhold_dpad_cut = p.reset_menu_backoff_on_cut
                    && (b & DPAD_MASK) != 0
                    && self.post_cut_confirm_armed
                    && self.last_lit_hash.is_some();
                if withhold_dpad_hash || withhold_dpad_cut {
                    self.menu_cursor += 1;
                    b = p.menu_taps[self.menu_cursor % p.menu_taps.len()];
                    self.post_cut_confirm_armed = false;
                }
                self.menu_cursor += 1;
                self.prev_nudge_interval = self.nudge_interval;
                let reason = if is_waiting {
                    Reason::Waiting
                } else {
                    // The first nudge has no predecessor; back off only between nudges.
                    if self.last_hold_start.is_some() {
                        let grown = (self.nudge_interval as f64 * p.nudge_backoff).round() as u64;
                        self.nudge_interval = grown.min(p.nudge_max_fields);
                    }
                    Reason::Nudge
                };
                let confirm_hash = if is_waiting
                    && (b == A_MASK || b == START_MASK)
                    && self.menu_static_run >= p.static_fields
                {
                    self.menu_static_hash
                } else {
                    None
                };
                let confirm_visual = if p.reset_menu_backoff_on_cut
                    && (b == A_MASK || b == START_MASK)
                {
                    self.last_visual.map(|pre_visual| ConfirmVisualWatch {
                        pre_visual,
                        pre_visual_field: self.last_visual_field,
                        span_start: field,
                        saw_abrupt_cut: false,
                    })
                } else {
                    None
                };
                let hold = self.tap(field, b, reason);
                self.pending_confirm_hash = confirm_hash;
                self.pending_confirm_visual = confirm_visual;
                Some(hold)
            } else {
                None
            }
        } else if self.waiting(field) {
            let b = p.waiting_taps[self.waiting_cursor % p.waiting_taps.len()];
            self.waiting_cursor += 1;
            self.wander_motion_fields = 0;
            self.wander_motion_changes = 0;
            self.last_wander_nudge = Some(field);
            if (b & START_MASK) != 0 {
                while p
                    .early_probe_start_fields
                    .get(self.next_probe_start_idx)
                    .is_some_and(|&target| field >= target)
                {
                    self.next_probe_start_idx += 1;
                }
            }
            Some(self.tap(field, b, Reason::Waiting))
        } else if p
            .early_probe_start_fields
            .get(self.next_probe_start_idx)
            .is_some_and(|&target| field >= target)
        {
            while p
                .early_probe_start_fields
                .get(self.next_probe_start_idx)
                .is_some_and(|&target| field >= target)
            {
                self.next_probe_start_idx += 1;
            }
            if self
                .recovery
                .as_ref()
                .is_some_and(|r| r.suppress_wander_start(false))
            {
                self.next_free = field + p.tap_fields + p.release_fields;
                None
            } else {
                self.last_wander_nudge = Some(field);
                // Align the regular wander nudge cycle after START so A/DDOWN/DRIGHT follow.
                self.wander_nudge_cursor = 1;
                Some(self.tap(field, START_MASK, Reason::Nudge))
            }
        } else if p.wander_nudge_fields.is_some_and(|every| {
            let since = self
                .last_wander_nudge
                .map_or_else(|| field.saturating_sub(p.menu_until_field), |s| field.saturating_sub(s));
            since >= every
        }) {
            let mut b = p.wander_nudge_taps[self.wander_nudge_cursor % p.wander_nudge_taps.len()];
            self.wander_nudge_cursor += 1;
            self.last_wander_nudge = Some(field);
            if p.confirm_pulsing_menu_before_dpad {
                if b == DRIGHT_MASK
                    && self
                        .pulsing_watch
                        .as_ref()
                        .is_some_and(|pw| pw.replace_next_dright)
                    && !self
                        .recovery
                        .as_ref()
                        .is_some_and(Recovery::harmful_start_latched)
                {
                    b = START_MASK;
                    self.pulsing_watch = None;
                } else if b == A_MASK {
                    if let (Some(pw), Some(cur_v)) = (&mut self.pulsing_watch, self.last_visual) {
                        if field >= pw.cut_field + 90 {
                            let uniq = pw
                                .recent_hashes
                                .iter()
                                .copied()
                                .collect::<BTreeSet<_>>()
                                .len();
                            let is_pulsing = (1..=6).contains(&uniq)
                                || visual::static_tiles(
                                    &pw.cut_visual,
                                    &cur_v,
                                    visual::STATIC_TILE_MAX_L1,
                                ) >= 42;
                            if is_pulsing {
                                pw.a_probe = Some(PulsingAProbe {
                                    pre_hashes: pw
                                        .recent_hashes
                                        .iter()
                                        .rev()
                                        .take(30)
                                        .copied()
                                        .collect(),
                                    pre_visual: cur_v,
                                    check_from: field + p.tap_fields,
                                    check_until: field + p.tap_fields + 30,
                                    saw_change: false,
                                });
                            }
                        }
                    }
                }
            }
            if b != START_MASK && self.in_low_entropy_submenu(field) {
                self.last_submenu_escape = Some(field);
                Some(self.tap(field, B_MASK, Reason::MenuExit))
            } else if b == START_MASK
                && self
                    .recovery
                    .as_ref()
                    .is_some_and(|r| r.suppress_wander_start(false))
            {
                self.next_free = field + p.tap_fields + p.release_fields;
                None
            } else {
                Some(self.tap(field, b, Reason::Nudge))
            }
        } else {
            let (dirs, mag) = (p.directions, f64::from(p.stick_magnitude));
            let angle = self.rng.below(u64::from(dirs)) as f64 * std::f64::consts::TAU / f64::from(dirs);
            let buttons = p.wander_buttons[self.rng.below(p.wander_buttons.len() as u64) as usize];
            let span = p.wander_hold_max - p.wander_hold_min + 1;
            let len = p.wander_hold_min + self.rng.below(span);
            let pad = PadState {
                buttons,
                stick_x: (mag * angle.cos()).round() as i8,
                stick_y: (mag * angle.sin()).round() as i8,
            };
            Some(self.start(field, len, pad, Reason::Wander))
        };
        match hold {
            Some(h) => (h.pad, Some(h)),
            None => (PadState::NEUTRAL, None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXPLORE: &str = include_str!("../policy/explore.toml");

    fn run(policy: &Policy, fields: u64, obs: impl Fn(u64) -> FieldObservation) -> Vec<Hold> {
        let mut d = Driver::new(policy.clone());
        let mut holds = Vec::new();
        for f in 0..fields {
            let (_, started) = d.pad_for(f);
            holds.extend(started);
            d.observe(f, obs(f));
        }
        holds
    }

    #[test]
    fn shipped_policy_parses() {
        Policy::parse(EXPLORE).unwrap();
    }

    #[test]
    fn never_presses_when_the_guest_never_polls() {
        let p = Policy::parse(EXPLORE).unwrap();
        let holds = run(&p, 20_000, |_| FieldObservation { polled: false, frame_changed: true, ..Default::default() });
        assert!(holds.is_empty());
    }

    #[test]
    fn static_polled_screen_gets_waiting_taps_after_first_input() {
        let p = Policy::parse(EXPLORE).unwrap();
        let holds = run(&p, 1200, |_| FieldObservation { polled: true, frame_changed: false, ..Default::default() });
        assert!(!holds.is_empty());
        assert!(holds.iter().all(|h| h.reason == Reason::Waiting));
        assert!(holds[0].from_field >= p.first_input_field);
        assert_eq!(holds[0].pad.buttons, p.menu_taps[0]);
        for w in holds.windows(2) {
            assert!(w[1].from_field >= w[0].to_field + p.release_fields);
        }
    }

    /// A still, polled prompt whose cursor starts on an option that returns
    /// to the same prompt (a missing-accessory "retry") is left only by
    /// moving the cursor before confirming. Both tap cycles must do that.
    #[test]
    fn a_static_prompt_gets_a_cursor_move_then_a_confirm() {
        let p = Policy::parse(EXPLORE).unwrap();
        let dpad = ["DUP", "DDOWN", "DLEFT", "DRIGHT"]
            .into_iter()
            .fold(0, |mask, name| mask | button_mask(name).unwrap());
        let confirm = button_mask("A").unwrap();
        let moves_then_confirms = |holds: &[&Hold]| {
            holds
                .windows(2)
                .any(|w| w[0].pad.buttons & dpad != 0 && w[1].pad.buttons == confirm)
        };
        let holds = run(&p, p.menu_until_field + 3600, |_| FieldObservation {
            polled: true,
            frame_changed: false,
            ..Default::default()
        });
        let (menu, wander): (Vec<&Hold>, Vec<&Hold>) =
            holds.iter().partition(|h| h.from_field < p.menu_until_field);
        assert!(moves_then_confirms(&menu), "menu phase: {menu:?}");
        // Wander holds interleave with waiting taps on a still screen.
        let waiting: Vec<&Hold> =
            wander.into_iter().filter(|h| h.reason == Reason::Waiting).collect();
        assert!(moves_then_confirms(&waiting), "wander-phase waiting taps: {waiting:?}");
    }

    #[test]
    fn animated_polled_screen_gets_backed_off_nudges() {
        let p = Policy::parse(EXPLORE).unwrap();
        let holds = run(&p, p.menu_until_field, |_| FieldObservation { polled: true, frame_changed: true, ..Default::default() });
        assert!(holds.len() >= 3);
        assert!(holds.iter().all(|h| h.reason == Reason::Nudge));
        let gaps: Vec<u64> = holds.windows(2).map(|w| w[1].from_field - w[0].from_field).collect();
        assert_eq!(gaps[0], p.nudge_initial_fields, "{gaps:?}");
        assert!(gaps.windows(2).all(|g| g[1] >= g[0]), "{gaps:?}");
        assert!(gaps.iter().all(|&g| g <= p.nudge_max_fields), "{gaps:?}");
    }

    #[test]
    fn wander_phase_moves_the_stick_and_is_seed_deterministic() {
        let p = Policy::parse(EXPLORE).unwrap();
        let obs = |f: u64| FieldObservation { polled: true, frame_changed: f.is_multiple_of(2), ..Default::default() };
        let a = run(&p, p.menu_until_field + 3600, obs);
        let b = run(&p, p.menu_until_field + 3600, obs);
        assert_eq!(a, b);
        let wander: Vec<_> = a.iter().filter(|h| h.reason == Reason::Wander).collect();
        assert!(wander.len() > 5);
        assert!(wander.iter().any(|h| h.pad.stick_x != 0 || h.pad.stick_y != 0));
        let other = Policy::parse(&EXPLORE.replace("seed = 1", "seed = 2")).unwrap();
        assert_ne!(a, run(&other, other.menu_until_field + 3600, obs));
    }

    #[test]
    fn animated_wander_exercises_start_and_dpad_during_late_probe_window() {
        let start = button_mask("START").unwrap();
        let ddown = button_mask("DDOWN").unwrap();
        let dright = button_mask("DRIGHT").unwrap();
        let a_btn = button_mask("A").unwrap();
        let probe_start = 100 * FIELDS_PER_SECOND;
        let probe_end = 120 * FIELDS_PER_SECOND;
        let obs = |f: u64| FieldObservation { polled: true, frame_changed: f.is_multiple_of(2), ..Default::default() };

        // Shipped policy exercises START, D-pad, A, and analog stick during [100s, 120s].
        let p = Policy::parse(EXPLORE).unwrap();
        let holds = run(&p, probe_end, obs);
        let in_probe: Vec<&Hold> =
            holds.iter().filter(|h| h.to_field > probe_start && h.from_field < probe_end).collect();
        assert!(in_probe.iter().any(|h| h.reason == Reason::Nudge && h.pad.buttons == start));
        assert!(in_probe.iter().any(|h| h.reason == Reason::Nudge && h.pad.buttons == ddown));
        assert!(in_probe.iter().any(|h| h.reason == Reason::Nudge && h.pad.buttons == dright));
        assert!(in_probe.iter().any(|h| h.reason == Reason::Nudge && h.pad.buttons == a_btn));
        assert!(in_probe.iter().any(|h| h.reason == Reason::Wander && (h.pad.stick_x != 0 || h.pad.stick_y != 0)));
        // Wander nudges must stay bounded (clean neutral-stick taps, minority of probe time).
        let nudge_fields: u64 = in_probe
            .iter()
            .filter(|h| h.reason == Reason::Nudge)
            .map(|h| {
                assert_eq!(h.pad.stick_x, 0);
                assert_eq!(h.pad.stick_y, 0);
                h.to_field - h.from_field
            })
            .sum();
        assert!(nudge_fields < 120, "nudges should stay compact, got {nudge_fields} fields");

        // Across seeds, [100s, 120s] always delivers at least one START and one D-pad edge.
        let dpad = ddown | dright | button_mask("DUP").unwrap() | button_mask("DLEFT").unwrap();
        for seed in 1..=20 {
            let seeded = Policy::parse(&EXPLORE.replace("seed = 1", &format!("seed = {seed}"))).unwrap();
            let h = run(&seeded, probe_end, obs);
            let w: Vec<&Hold> = h.iter().filter(|x| x.to_field > probe_start && x.from_field < probe_end).collect();
            assert!(w.iter().any(|x| x.pad.buttons & start != 0), "seed {seed} missed START in probe");
            assert!(w.iter().any(|x| x.pad.buttons & dpad != 0), "seed {seed} missed D-pad in probe");
        }
    }

    #[test]
    fn rejects_bad_policies() {
        assert!(matches!(
            Policy::parse(&EXPLORE.replace("\"START\"", "\"TURBO\"")),
            Err(PolicyError::UnknownButton(_))
        ));
        assert!(matches!(
            Policy::parse(&EXPLORE.replace("policy.v1", "policy.v9")),
            Err(PolicyError::Schema(_))
        ));
        assert!(matches!(
            Policy::parse(&EXPLORE.replace("nudge_backoff = 1.5", "nudge_backoff = 0.5")),
            Err(PolicyError::Invalid(_))
        ));
        assert!(matches!(
            Policy::parse(&EXPLORE.replace("nudge_every_s = 2.5", "nudge_every_s = 0.0")),
            Err(PolicyError::Invalid(_))
        ));
        assert!(matches!(
            Policy::parse(&EXPLORE.replace("nudge_every_s = 2.5\n", "")),
            Err(PolicyError::Invalid(_))
        ));
        assert!(matches!(
            Policy::parse(&EXPLORE.replace("early_probe_start_s = [100.0, 140.0]", "early_probe_start_s = [60.0]")),
            Err(PolicyError::Invalid(_))
        ));
        assert!(matches!(
            Policy::parse(&EXPLORE.replace("submenu_escape_max_hashes = 16", "submenu_escape_max_hashes = 0")),
            Err(PolicyError::Invalid(_))
        ));
        assert!(matches!(
            Policy::parse(&EXPLORE.replace("early_probe_start_window_s = 20.0", "early_probe_start_window_s = 0.0")),
            Err(PolicyError::Invalid(_))
        ));
        // Omitting both wander.nudge_* keys remains valid (legacy explore-v2 shape).
        let legacy = EXPLORE
            .lines()
            .filter(|l| !l.starts_with("nudge_every_s") && !l.starts_with("nudge_taps"))
            .collect::<Vec<_>>()
            .join("\n");
        Policy::parse(&legacy).unwrap();
    }

    #[test]
    fn shipped_policy_is_confirm_first_caps_nudge_at_4s_and_has_b_escape() {
        let p = Policy::parse(EXPLORE).unwrap();
        let dpad = DUP_MASK | DDOWN_MASK | button_mask("DLEFT").unwrap() | DRIGHT_MASK;
        assert_eq!(p.nudge_max_fields, 4 * FIELDS_PER_SECOND);
        assert!(p.menu_taps.len() >= 6);
        assert!(p.menu_taps[..4].iter().all(|&b| (b & dpad) == 0));
        assert_eq!(p.wander_nudge_taps[0], START_MASK);
        assert_eq!(p.wander_nudge_taps[1], A_MASK);
        assert_eq!(p.waiting_taps[0], START_MASK);
        assert!(p.waiting_taps.contains(&B_MASK));
        assert_eq!(
            p.early_probe_start_fields,
            vec![100 * FIELDS_PER_SECOND, 140 * FIELDS_PER_SECOND]
        );
    }

    #[test]
    fn confirm_before_dpad_skips_ddown_when_confirm_advances_menu() {
        let p = Policy::parse(EXPLORE).unwrap();
        // Each static confirm advances to a new screen hash, so DDOWN must be skipped
        // in favor of confirming the default item on the newly entered screen.
        let mut d = Driver::new(p.clone());
        let mut screen = 1u64;
        let mut holds = Vec::new();
        for f in 0..1200 {
            let (_, started) = d.pad_for(f);
            if let Some(h) = started {
                holds.push(h);
            }
            let prev_screen = screen;
            if holds.last().is_some_and(|h| f == h.to_field && (h.pad.buttons == START_MASK || h.pad.buttons == A_MASK)) {
                screen += 1;
            }
            d.observe(
                f,
                FieldObservation {
                    polled: true,
                    frame_changed: screen != prev_screen,
                    lit_hash: Some(screen),
                    ..Default::default()
                },
            );
        }
        assert!(holds.len() >= 6, "{holds:?}");
        assert!(
            holds.iter().all(|h| (h.pad.buttons & DPAD_MASK) == 0),
            "DDOWN must be withheld when prior confirm changed screen: {holds:?}"
        );
    }

    #[test]
    fn low_entropy_submenu_triggers_b_escape_while_high_entropy_gameplay_does_not() {
        let p = Policy::parse(EXPLORE).unwrap();
        // Blinking 4-frame submenu during wander: low entropy triggers clean B MenuExit.
        let submenu_holds = run(&p, p.menu_until_field + 1800, |f| FieldObservation {
            polled: true,
            frame_changed: true,
            lit_hash: Some(f % 4),
            ..Default::default()
        });
        let b_escapes: Vec<_> = submenu_holds
            .iter()
            .filter(|h| h.reason == Reason::MenuExit && h.pad.buttons == B_MASK)
            .collect();
        assert!(!b_escapes.is_empty(), "expected B escape on low-entropy submenu");
        assert!(b_escapes.iter().all(|h| h.pad.stick_x == 0 && h.pad.stick_y == 0));

        // Negative control: high-entropy gameplay never triggers MenuExit B escape.
        let gameplay_holds = run(&p, p.menu_until_field + 1800, |f| FieldObservation {
            polled: true,
            frame_changed: true,
            lit_hash: Some(f + 1),
            ..Default::default()
        });
        assert!(
            gameplay_holds.iter().all(|h| h.reason != Reason::MenuExit),
            "high-entropy gameplay must not trigger submenu B escape"
        );
    }

    #[test]
    fn pause_waiting_resets_to_start_and_probe_windows_fire_early_start() {
        let p = Policy::parse(EXPLORE).unwrap();
        // First static wait at 76s consumes START and A; then 5s of motion at 79..84s resets
        // waiting_cursor so a new static PAUSE screen at 84s receives START first.
        let holds = run(&p, 90 * FIELDS_PER_SECOND, |f| {
            let moving = (79 * FIELDS_PER_SECOND..84 * FIELDS_PER_SECOND).contains(&f)
                || f < 76 * FIELDS_PER_SECOND;
            FieldObservation {
                polled: true,
                frame_changed: moving,
                lit_hash: Some(if moving { f + 1 } else { 999 }),
                ..Default::default()
            }
        });
        let pause_taps: Vec<_> = holds
            .iter()
            .filter(|h| h.from_field >= 84 * FIELDS_PER_SECOND && h.reason == Reason::Waiting)
            .collect();
        assert!(!pause_taps.is_empty(), "expected waiting taps on pause screen");
        assert_eq!(pause_taps[0].pad.buttons, START_MASK, "PAUSE screen must receive START first");

        // Both probe windows [100s, 120s] and [140s, 160s] deliver an early START within 3s across seeds.
        let obs = |f: u64| FieldObservation {
            polled: true,
            frame_changed: true,
            lit_hash: Some(f + 1),
            ..Default::default()
        };
        for seed in 1..=10 {
            let seeded = Policy::parse(&EXPLORE.replace("seed = 1", &format!("seed = {seed}"))).unwrap();
            let h = run(&seeded, 160 * FIELDS_PER_SECOND, obs);
            for probe_start in [100 * FIELDS_PER_SECOND, 140 * FIELDS_PER_SECOND] {
                let first_start = h
                    .iter()
                    .find(|x| x.from_field >= probe_start && x.pad.buttons == START_MASK)
                    .expect("START in probe window");
                assert!(
                    first_start.from_field <= probe_start + 3 * FIELDS_PER_SECOND,
                    "seed {seed} probe {probe_start} fired START too late at {}",
                    first_start.from_field
                );
            }
        }

        // Polling gap spanning [100s, 120s] expires the 100s probe START instead of
        // firing a stale START when polling resumes at 121s, while 140s still fires.
        // Omit periodic wander nudges so only early_probe_start_s can emit Reason::Nudge.
        let gap_text = EXPLORE
            .lines()
            .filter(|l| !l.starts_with("nudge_every_s") && !l.starts_with("nudge_taps"))
            .collect::<Vec<_>>()
            .join("\n");
        let gap_policy = Policy::parse(&gap_text).unwrap();
        let gap_holds = run(&gap_policy, 145 * FIELDS_PER_SECOND, |f| {
            let in_gap = (100 * FIELDS_PER_SECOND..121 * FIELDS_PER_SECOND).contains(&f);
            FieldObservation {
                polled: !in_gap,
                frame_changed: true,
                lit_hash: Some(f + 1),
                ..Default::default()
            }
        });
        assert!(
            gap_holds.iter().all(|h| {
                !(121 * FIELDS_PER_SECOND..140 * FIELDS_PER_SECOND).contains(&h.from_field)
                    || h.reason != Reason::Nudge
            }),
            "expired 100s probe START must not fire after polling resumes at 121s"
        );
        let fallback_start = gap_holds
            .iter()
            .find(|h| {
                h.from_field >= 140 * FIELDS_PER_SECOND
                    && h.reason == Reason::Nudge
                    && h.pad.buttons == START_MASK
            })
            .expect("140s probe START must still fire");
        assert!(fallback_start.from_field <= 143 * FIELDS_PER_SECOND);
    }
}

#[cfg(test)]
mod recovery_tests;
