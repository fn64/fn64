//! Adaptive, title-agnostic controller driver.
//!
//! The driver sees only emulator-level observations per VI field: controller
//! reads, changes to the presented frame, and its hash. Every
//! threshold and button list comes from a policy file; nothing here knows a
//! title. Decisions depend only on those observations, the field number, and a
//! seeded PRNG, so a replay of the same ROM makes the same decisions.

use serde::Deserialize;
use sha2::{Digest, Sha256};

pub const POLICY_SCHEMA: &str = "fn64.stage-d.policy.v1";
pub const FIELDS_PER_SECOND: u64 = 60;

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
    /// Until the game leaves its title, every Nth nudge on an animated polled
    /// screen, and every Nth wander hold, presses START; 0 keeps the plain
    /// menu cycle and wander.
    #[serde(default)]
    nudge_start_every: u64,
    menu_taps: Vec<Vec<String>>,
    wander: RawWander,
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
    nudge_start_every: u64,
    menu_taps: Vec<u16>,
    wander_hold_min: u64,
    wander_hold_max: u64,
    stick_magnitude: i8,
    directions: u32,
    wander_buttons: Vec<u16>,
    waiting_taps: Vec<u16>,
}

const START: u16 = 0x1000;

pub fn button_mask(name: &str) -> Result<u16, PolicyError> {
    Ok(match name {
        "A" => 0x8000,
        "B" => 0x4000,
        "Z" => 0x2000,
        "START" => START,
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
    pub fn parse(text: &str) -> Result<Self, PolicyError> {
        let raw: RawPolicy = toml::from_str(text).map_err(|e| PolicyError::Parse(e.to_string()))?;
        if raw.schema != POLICY_SCHEMA {
            return Err(PolicyError::Schema(raw.schema));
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
        Ok(Self {
            name: raw.name,
            sha256_hex: Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect(),
            seed: raw.seed,
            tap_fields: raw.tap_fields,
            release_fields: raw.release_fields,
            poll_window_fields: raw.poll_window_fields,
            static_fields: raw.static_fields,
            first_input_field: secs(raw.first_input_s, "first_input_s")?,
            menu_until_field: secs(raw.menu_until_s, "menu_until_s")?,
            nudge_initial_fields,
            nudge_backoff: raw.nudge_backoff,
            nudge_max_fields,
            nudge_start_every: raw.nudge_start_every,
            menu_taps,
            wander_hold_min,
            wander_hold_max,
            stick_magnitude: raw.wander.stick_magnitude,
            directions: raw.wander.directions,
            wander_buttons,
            waiting_taps,
        })
    }
}

/// What the emulator showed during one completed VI field.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FieldObservation {
    pub polled: bool,
    pub frame_changed: bool,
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

pub struct Driver {
    policy: Policy,
    rng: Rng,
    current: Option<Hold>,
    /// First field a new hold may start (after the release gap).
    next_free: u64,
    last_poll: Option<u64>,
    static_since: u64,
    field_hashes: [Option<u64>; 2],
    alternating_fields: u64,
    last_hold_start: Option<u64>,
    nudge_interval: u64,
    menu_cursor: usize,
    waiting_cursor: usize,
    nudges: u64,
    wanders: u64,
    start_pressed: bool,
    /// Set at the first still polled screen after a START: the game has left
    /// its title or attract loop, so animated screens are menus or play. A
    /// still screen before any START is a logo or notice, not proof of that.
    past_title: bool,
}

impl Driver {
    pub fn new(policy: Policy) -> Self {
        Self {
            rng: Rng(policy.seed),
            nudge_interval: policy.nudge_initial_fields,
            policy,
            current: None,
            next_free: 0,
            last_poll: None,
            static_since: 0,
            field_hashes: [None; 2],
            alternating_fields: 0,
            last_hold_start: None,
            menu_cursor: 0,
            waiting_cursor: 0,
            nudges: 0,
            wanders: 0,
            start_pressed: false,
            past_title: false,
        }
    }


    /// Fold in what happened during `field`.
    pub fn observe(&mut self, field: u64, obs: FieldObservation, frame_hash: Option<u64>) {
        if obs.polled {
            self.last_poll = Some(field);
        }
        if obs.frame_changed {
            self.static_since = field + 1;
        }
        // A still image can alternate between two field hashes. End only
        // forced STARTs, leaving the ordinary nudge and waiting timers intact.
        let parity = (field % 2) as usize;
        if self.start_pressed && self.polling(field) && frame_hash.is_some()
            && frame_hash == self.field_hashes[parity] && frame_hash != self.field_hashes[1 - parity]
        {
            self.alternating_fields += 1;
            self.past_title |= self.alternating_fields >= self.policy.static_fields;
        } else {
            self.alternating_fields = 0;
        }
        self.field_hashes[parity] = frame_hash;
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
        self.last_hold_start = Some(field);
        // A wait or wander hold restarts the static clock so the same still
        // frame does not trigger back-to-back taps.
        self.static_since = field;
        hold
    }

    fn tap(&mut self, field: u64, buttons: u16, reason: Reason) -> Hold {
        self.start_pressed |= buttons & START != 0;
        let pad = PadState { buttons, ..PadState::NEUTRAL };
        self.start(field, self.policy.tap_fields, pad, reason)
    }

    fn start_cadence_due(&self, count: u64) -> bool {
        let every = self.policy.nudge_start_every;
        every != 0 && !self.past_title && count % every == 0
    }

    /// The pad for `field`, plus the hold it starts if a new one begins here.
    pub fn pad_for(&mut self, field: u64) -> (PadState, Option<Hold>) {
        if let Some(h) = self.current {
            if field < h.to_field {
                return (h.pad, None);
            }
            self.current = None;
            self.next_free = h.to_field + self.policy.release_fields;
        }
        if field < self.next_free || field < self.policy.first_input_field || !self.polling(field) {
            return (PadState::NEUTRAL, None);
        }
        let p = &self.policy;
        let since_last = self.last_hold_start.map_or(u64::MAX, |s| field - s);
        let hold = if field < p.menu_until_field {
            if self.waiting(field) {
                let b = p.menu_taps[self.menu_cursor % p.menu_taps.len()];
                self.menu_cursor += 1;
                self.past_title |= self.start_pressed;
                Some(self.tap(field, b, Reason::Waiting))
            } else if since_last >= self.nudge_interval {
                // Animated titles and attract loops usually answer only START,
                // so it recurs among the nudges instead of once per menu cycle.
                let b = if self.start_cadence_due(self.nudges) {
                    // A START the cycle was about to press is spent here, so a
                    // later still prompt gets the same tap it would under the
                    // plain cycle.
                    if p.menu_taps[self.menu_cursor % p.menu_taps.len()] == START {
                        self.menu_cursor += 1;
                    }
                    START
                } else {
                    let b = p.menu_taps[self.menu_cursor % p.menu_taps.len()];
                    self.menu_cursor += 1;
                    b
                };
                self.nudges += 1;
                // The first nudge has no predecessor; back off only between nudges.
                if self.last_hold_start.is_some() {
                    let grown = (self.nudge_interval as f64 * p.nudge_backoff).round() as u64;
                    self.nudge_interval = grown.min(p.nudge_max_fields);
                }
                Some(self.tap(field, b, Reason::Nudge))
            } else {
                None
            }
        } else if self.waiting(field) {
            let b = p.waiting_taps[self.waiting_cursor % p.waiting_taps.len()];
            self.waiting_cursor += 1;
            self.past_title |= self.start_pressed;
            Some(self.tap(field, b, Reason::Waiting))
        } else if self.start_cadence_due(self.wanders) {
            // Still on a title or attract loop after the menu phase: wander
            // buttons never include START, so the cadence carries on here.
            self.wanders += 1;
            Some(self.tap(field, START, Reason::Wander))
        } else {
            self.wanders += 1;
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
            d.observe(f, obs(f), None);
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
        let holds = run(&p, 20_000, |_| FieldObservation { polled: false, frame_changed: true });
        assert!(holds.is_empty());
    }

    #[test]
    fn static_polled_screen_gets_waiting_taps_after_first_input() {
        let p = Policy::parse(EXPLORE).unwrap();
        let holds = run(&p, 1200, |_| FieldObservation { polled: true, frame_changed: false });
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
        let holds = run(&p, p.menu_until_field, |_| FieldObservation { polled: true, frame_changed: true });
        assert!(holds.len() >= 3);
        assert!(holds.iter().all(|h| h.reason == Reason::Nudge));
        let gaps: Vec<u64> = holds.windows(2).map(|w| w[1].from_field - w[0].from_field).collect();
        assert_eq!(gaps[0], p.nudge_initial_fields, "{gaps:?}");
        assert!(gaps.windows(2).all(|g| g[1] >= g[0]), "{gaps:?}");
        assert!(gaps.iter().all(|&g| g <= p.nudge_max_fields), "{gaps:?}");
    }

    #[test]
    fn animated_polled_screen_nudges_press_start_first_and_every_other_tap() {
        let p = Policy::parse(EXPLORE).unwrap();
        assert_eq!(p.nudge_start_every, 2);
        let start = button_mask("START").unwrap();
        let holds = run(&p, p.menu_until_field, |_| FieldObservation { polled: true, frame_changed: true });
        assert!(holds.len() >= 6, "{holds:?}");
        for (i, h) in holds.iter().enumerate() {
            if i % 2 == 0 {
                assert_eq!(h.pad.buttons, start, "nudge {i}: {holds:?}");
            }
        }
        assert!(holds.iter().any(|h| h.pad.buttons != start), "the menu cycle still runs: {holds:?}");
    }

    /// Once a still polled screen after a START shows the game reached a menu
    /// or prompt, animated screens (menus with moving backgrounds, play) get
    /// the plain cycle: a forced START there can back out of a menu or pause play.
    #[test]
    fn the_start_cadence_ends_at_the_first_still_polled_screen_after_a_start() {
        let p = Policy::parse(EXPLORE).unwrap();
        let plain = Policy::parse(&EXPLORE.replace("nudge_start_every = 2\n", "")).unwrap();
        let prompt_then_animated = |f: u64| FieldObservation { polled: true, frame_changed: !(200..260).contains(&f) };
        let taps = |policy: &Policy| -> Vec<u16> {
            run(policy, policy.menu_until_field, prompt_then_animated)
                .into_iter()
                .map(|h| h.pad.buttons)
                .collect()
        };
        let holds = run(&p, p.menu_until_field, prompt_then_animated);
        assert!(holds.iter().any(|h| h.reason == Reason::Waiting), "{holds:?}");
        assert_eq!(taps(&p), taps(&plain));
    }

    #[test]
    fn a_still_logo_before_the_title_keeps_the_start_cadence() {
        let p = Policy::parse(EXPLORE).unwrap();
        let logo_then_title = |f: u64| FieldObservation { polled: true, frame_changed: f >= 200 };
        let holds = run(&p, p.menu_until_field, logo_then_title);
        assert_eq!(holds[0].reason, Reason::Waiting, "{holds:?}");
        let nudges: Vec<u16> =
            holds.iter().filter(|h| h.reason == Reason::Nudge).map(|h| h.pad.buttons).collect();
        assert!(nudges.len() >= 4, "{holds:?}");
        assert!(nudges.iter().step_by(2).all(|&b| b == START), "{holds:?}");
    }

    #[test]
    fn a_repeating_field_pair_after_start_ends_only_the_extra_taps() {
        let p = Policy::parse(EXPLORE).unwrap();
        let fields = p.menu_until_field + 1200;
        let animated = |_| FieldObservation { polled: true, frame_changed: true };
        let alternating = |range: std::ops::Range<u64>| {
            let mut driver = Driver::new(p.clone());
            let mut holds = Vec::new();
            for f in 0..fields {
                holds.extend(driver.pad_for(f).1);
                let hash = if range.contains(&f) { f % 2 } else { f + 2 };
                driver.observe(f, animated(f), Some(hash));
            }
            holds
        };
        let plain = Policy::parse(&EXPLORE.replace("nudge_start_every = 2\n", "")).unwrap();
        assert_eq!(alternating(300..400), run(&plain, fields, animated));
        assert_eq!(alternating(0..p.first_input_field), run(&p, fields, animated));
        assert_eq!(alternating(300..300 + p.static_fields - 1), run(&p, fields, animated));
        let wander = alternating(p.menu_until_field..fields);
        let starts = wander.iter().filter(|h| h.reason == Reason::Wander && h.pad.buttons == START);
        assert_eq!(starts.count(), 1);
    }

    #[test]
    fn wander_phase_presses_start_until_the_game_leaves_its_title() {
        let p = Policy::parse(EXPLORE).unwrap();
        let fields = p.menu_until_field + 3600;
        let wander_starts = |holds: &[Hold]| {
            holds.iter().filter(|h| h.reason == Reason::Wander && h.pad.buttons == START).count()
        };
        let attract = run(&p, fields, |_| FieldObservation { polled: true, frame_changed: true });
        let wander = attract.iter().filter(|h| h.reason == Reason::Wander).count();
        assert!(wander_starts(&attract) * 2 >= wander - 1, "{attract:?}");
        let menu_then_play = |f: u64| FieldObservation { polled: true, frame_changed: !(400..500).contains(&f) };
        let played = run(&p, fields, menu_then_play);
        assert_eq!(wander_starts(&played), 0, "{played:?}");
        let plain = Policy::parse(&EXPLORE.replace("nudge_start_every = 2\n", "")).unwrap();
        assert_eq!(wander_starts(&run(&plain, fields, |_| FieldObservation { polled: true, frame_changed: true })), 0);
    }

    #[test]
    fn nudge_start_cadence_is_opt_in_and_leaves_static_screen_taps_alone() {
        let plain = Policy::parse(&EXPLORE.replace("nudge_start_every = 2\n", "")).unwrap();
        assert_eq!(plain.nudge_start_every, 0);
        let animated = |_| FieldObservation { polled: true, frame_changed: true };
        let holds = run(&plain, plain.menu_until_field, animated);
        let cycle: Vec<u16> = holds.iter().map(|h| h.pad.buttons).collect();
        let expected: Vec<u16> =
            (0..cycle.len()).map(|i| plain.menu_taps[i % plain.menu_taps.len()]).collect();
        assert_eq!(cycle, expected);
        let p = Policy::parse(EXPLORE).unwrap();
        let still = |_| FieldObservation { polled: true, frame_changed: false };
        assert_eq!(run(&p, p.menu_until_field, still), run(&plain, plain.menu_until_field, still));
        // An animated title, then a still prompt: the prompt's taps match the
        // plain cycle, because the forced START spent the cycle's own START.
        let title_then_prompt = |f: u64| FieldObservation { polled: true, frame_changed: f < 250 };
        let waiting = |policy: &Policy| -> Vec<u16> {
            run(policy, policy.menu_until_field, title_then_prompt)
                .into_iter()
                .filter(|h| h.reason == Reason::Waiting)
                .map(|h| h.pad.buttons)
                .collect()
        };
        assert_eq!(waiting(&p), waiting(&plain));
        assert!(!waiting(&p).is_empty());
    }

    #[test]
    fn wander_phase_moves_the_stick_and_is_seed_deterministic() {
        let p = Policy::parse(EXPLORE).unwrap();
        let obs = |f: u64| FieldObservation { polled: true, frame_changed: f % 2 == 0 };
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
    }
}
