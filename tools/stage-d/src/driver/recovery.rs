use super::{
    button_mask, visual, FieldObservation, Hold, PolicyError, Reason, A_MASK, B_MASK, DDOWN_MASK,
    DUP_MASK, START_MASK,
};
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

const ATTRACT_FOLLOWUP_CUTOFF: u64 = 6600;

#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "String")]
struct Button(u16);

impl TryFrom<String> for Button {
    type Error = PolicyError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        button_mask(&value).map(Self)
    }
}

fn default_one() -> usize {
    1
}

fn default_180() -> u64 {
    180
}

fn default_30() -> u64 {
    30
}

fn default_900() -> usize {
    900
}

fn default_cutscene_b_tap() -> Button {
    Button(B_MASK)
}

fn default_12_usize() -> usize {
    12
}

fn default_24_u64() -> u64 {
    24
}

fn default_75_u64() -> u64 {
    75
}

fn default_3_usize() -> usize {
    3
}

fn default_32_u8() -> u8 {
    32
}

fn default_4500_u64() -> u64 {
    4500
}

fn default_6600_u64() -> u64 {
    6600
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Rules {
    pub attach_declared_pak: bool,
    min_deliveries: usize,
    #[serde(default = "default_one")]
    max_interventions: usize,
    #[serde(default)]
    intervention_cooldown: u64,
    prompt_at: u64,
    prompt_tap: Button,
    window: usize,
    check_every: u64,
    #[serde(default)]
    menu_window: usize,
    #[serde(default)]
    menu_allow_sparse_poll: bool,
    menu_max_frames: usize,
    #[serde(default)]
    spatial_menu_min_static_tiles: u8,
    #[serde(default)]
    menu_b_noop_vertical_sweep: bool,
    #[serde(default = "default_12_usize")]
    menu_vertical_sweep_max_steps: usize,
    #[serde(default = "default_24_u64")]
    menu_sweep_tap_spacing: u64,
    menu_taps: Vec<Button>,
    #[serde(default)]
    menu_taps_alt: Vec<Button>,
    selection_blank: usize,
    selection_max_frames: usize,
    selection_taps: Vec<Button>,
    shoulder_taps: Vec<Button>,
    shoulder_loop_window: usize,
    shoulder_loop_min_period: usize,
    shoulder_loop_max_period: usize,
    shoulder_loop_min_frames: usize,
    #[serde(default)]
    shoulder_before_spatial_menu: bool,
    #[serde(default)]
    shoulder_reset_after_tap: bool,
    tap_spacing: u64,
    cancel_frames: usize,
    pause_window: usize,
    pause_min_frames: usize,
    pause_grace: usize,
    #[serde(default)]
    pause_collapse_min_pre: usize,
    #[serde(default)]
    pause_collapse_max_post: usize,
    #[serde(default)]
    pause_resume_taps: Vec<Button>,
    skip_tap: Button,
    #[serde(default)]
    suppress_harmful_wander_start: bool,
    #[serde(default)]
    start_gap_onset_window: u64,
    #[serde(default)]
    start_gap_min_fields: usize,
    #[serde(default)]
    start_gap_min_pre_frames: usize,
    #[serde(default = "default_180")]
    start_suppress_quiet_release_fields: u64,
    #[serde(default)]
    attract_followup_enabled: bool,
    #[serde(default = "default_75_u64")]
    attract_followup_delay: u64,
    #[serde(default = "default_3_usize")]
    attract_followup_max: usize,
    #[serde(default = "default_32_u8")]
    attract_scene_cut_min_tiles: u8,
    #[serde(default)]
    attract_followup_cancel_on_tap: bool,
    #[serde(default)]
    attract_followup_wander_requires_fade: bool,
    early_start_from: u64,
    early_start_until: u64,
    early_start_cutoff: u64,
    early_start_motion: usize,
    early_start_static: usize,
    early_start_cooldown: u64,
    early_start_steady_si: usize,
    audio_drop_pre_fields: u64,
    audio_drop_grace: u64,
    audio_drop_silence: u64,
    #[serde(default)]
    audio_drop_max_blank: usize,
    #[serde(default)]
    audio_drop_max_unpolled: usize,
    #[serde(default)]
    relight_start_min_blank: usize,
    #[serde(default = "default_180")]
    relight_start_silence_fields: u64,
    #[serde(default = "default_30")]
    relight_start_settle: u64,
    #[serde(default)]
    cutscene_b_at: u64,
    #[serde(default)]
    cutscene_b_until: u64,
    #[serde(default = "default_900")]
    cutscene_b_min_lit: usize,
    #[serde(default = "default_cutscene_b_tap")]
    cutscene_b_tap: Button,
    #[serde(default)]
    cutscene_max_blank_gap: usize,
    #[serde(default = "default_4500_u64")]
    cutscene_letterbox_from: u64,
    #[serde(default = "default_6600_u64")]
    cutscene_letterbox_until: u64,
    #[serde(default)]
    cutscene_letterbox_min_fields: usize,
    #[serde(default)]
    cutscene_skip_taps: Vec<Button>,
    #[serde(default)]
    cutscene_visual_gate: bool,
    fade_fields: usize,
    poll_gap: usize,
    gap_blank: usize,
    gap_pair_within: u64,
    settle_fields: u64,
}

impl Rules {
    pub(super) fn validate(&self, release: u64, tap: u64) -> Result<(), PolicyError> {
        let pause_collapse_set = self.pause_collapse_min_pre > 0 || self.pause_collapse_max_post > 0;
        let pause_collapse_bad = pause_collapse_set
            && (self.pause_collapse_min_pre == 0
                || self.pause_collapse_max_post == 0
                || self.pause_collapse_max_post >= self.pause_collapse_min_pre
                || self.pause_collapse_min_pre > self.pause_window);
        let start_gap_set = self.start_gap_onset_window > 0
            || self.start_gap_min_fields > 0
            || self.start_gap_min_pre_frames > 0;
        let start_gap_bad = start_gap_set
            && (self.start_gap_onset_window == 0
                || self.start_gap_min_fields == 0
                || self.start_gap_min_pre_frames == 0
                || self.start_gap_min_pre_frames > self.pause_window);
        let relight_bad = self.relight_start_min_blank > 0
            && (self.relight_start_min_blank >= self.fade_fields
                || self.relight_start_silence_fields == 0
                || self.relight_start_settle == 0);
        let cutscene_bad = (self.cutscene_b_at > 0 || self.cutscene_b_until > 0)
            && (self.cutscene_b_at == 0
                || self.cutscene_b_until < self.cutscene_b_at
                || self.cutscene_b_min_lit == 0);
        let spatial_menu_bad =
            usize::from(self.spatial_menu_min_static_tiles) > visual::TILE_COUNT;
        let menu_sweep_bad = self.menu_b_noop_vertical_sweep
            && (self.menu_vertical_sweep_max_steps == 0
                || self.menu_sweep_tap_spacing < release.saturating_add(tap));
        let attract_bad = self.attract_followup_enabled
            && (self.attract_followup_delay == 0
                || self.attract_followup_max == 0
                || self.attract_scene_cut_min_tiles == 0
                || usize::from(self.attract_scene_cut_min_tiles) > visual::TILE_COUNT);
        let letterbox_bad = self.cutscene_letterbox_min_fields > 0
            && (self.cutscene_letterbox_from == 0
                || self.cutscene_letterbox_until <= self.cutscene_letterbox_from);
        if self.min_deliveries == 0
            || self.max_interventions == 0
            || self.check_every == 0
            || self.window == 0
            || self.menu_window > self.window
            || self.prompt_at < self.window as u64
            || self.selection_blank > self.window / 2
            || self.cancel_frames == 0
            || self.cancel_frames as u64 > self.tap_spacing
            || self.pause_window == 0
            || self.pause_min_frames > self.pause_window
            || self
                .pause_window
                .saturating_mul(2)
                .saturating_add(self.pause_grace)
                > self.window
            || pause_collapse_bad
            || start_gap_bad
            || (self.suppress_harmful_wander_start
                && self.start_suppress_quiet_release_fields == 0)
            || relight_bad
            || cutscene_bad
            || spatial_menu_bad
            || menu_sweep_bad
            || attract_bad
            || letterbox_bad
            || self.fade_fields == 0
            || self.poll_gap == 0
            || self.settle_fields == 0
            || self.menu_taps.is_empty()
            || self.selection_taps.is_empty()
            || self.shoulder_taps.is_empty()
            || self.shoulder_loop_window == 0
            || self.shoulder_loop_window > self.window
            || self.shoulder_loop_min_period == 0
            || self.shoulder_loop_min_period > self.shoulder_loop_max_period
            || self.shoulder_loop_max_period >= self.shoulder_loop_window
            || self.shoulder_loop_min_frames == 0
            || self.shoulder_loop_min_frames > self.shoulder_loop_window
            || self.early_start_from == 0
            || self.early_start_from > self.early_start_until
            || self.early_start_until.saturating_add(tap) >= self.early_start_cutoff
            || self.early_start_motion == 0
            || self.early_start_static == 0
            || self.early_start_steady_si == 0
            || self.audio_drop_pre_fields == 0
            || self.audio_drop_grace == 0
            || self.audio_drop_silence == 0
            || self.tap_spacing < release.saturating_add(tap)
        {
            return Err(PolicyError::Invalid("invalid recovery window or tap sequence"));
        }
        Ok(())
    }
}

fn is_explore_reason(reason: Reason) -> bool {
    matches!(reason, Reason::Waiting | Reason::Nudge | Reason::Wander)
}

fn max_unpolled_run<'a>(samples: impl IntoIterator<Item = &'a Sample>) -> usize {
    let mut best = 0;
    let mut cur = 0;
    for s in samples {
        if s.polled {
            cur = 0;
        } else {
            cur += 1;
            best = best.max(cur);
        }
    }
    best
}

#[derive(Default)]
struct Sample {
    lit: Option<u64>,
    visual: Option<visual::FrameVisualSummary>,
    changed: bool,
    polled: bool,
    delivered: Option<u16>,
    delivered_in_wander: bool,
    delivered_wander_nudge: bool,
    delivered_from_recovery: bool,
}

pub(super) enum Action {
    Explore,
    Wait,
    Tap(u16, Reason),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SweepStage {
    Down,
    StepBackToBottom,
    ConfirmBottom(u8),
    Up,
    StepBackToTop,
    ConfirmTop(u8),
    Done,
}

#[derive(Clone, Copy, Debug)]
struct MenuSweep {
    backdrop: visual::FrameVisualSummary,
    stage: SweepStage,
    next: u64,
    steps_in_stage: usize,
    zero_change_streak: u8,
    extreme_centroid_y: Option<u8>,
    pre_step_visual: Option<visual::FrameVisualSummary>,
    awaiting_eval: bool,
}

impl MenuSweep {
    fn new(backdrop: visual::FrameVisualSummary, next: u64) -> Self {
        Self {
            backdrop,
            stage: SweepStage::Down,
            next,
            steps_in_stage: 0,
            zero_change_streak: 0,
            extreme_centroid_y: None,
            pre_step_visual: None,
            awaiting_eval: false,
        }
    }
}

#[derive(Default)]
enum Phase {
    #[default]
    Watching,
    Fading {
        until: u64,
    },
    Rest {
        until: u64,
        reason: Option<Reason>,
    },
    Taps {
        reason: Reason,
        next: u64,
        index: usize,
    },
    MenuSweep(MenuSweep),
    Done,
}

#[derive(Clone, Debug)]
enum AttractWatch {
    WatchingForCut {
        start_field: u64,
        in_wander: bool,
        pre_start_uniq: usize,
        audio_was_active: bool,
        pre_visual: visual::FrameVisualSummary,
        in_fade: bool,
        fade_len: usize,
    },
    Settling {
        cut_field: u64,
        fire_at: u64,
        in_wander: bool,
        pre_start_uniq: usize,
        audio_was_active: bool,
        post_visual: visual::FrameVisualSummary,
        post_hashes: BTreeSet<u64>,
    },
}

#[derive(Clone, Copy, Debug)]
struct AudioDropWatch {
    start_field: u64,
    silence_started: bool,
    silent_fields: u64,
    from_nudge: bool,
}

#[derive(Clone, Copy, Debug)]
struct StartGapWatch {
    start_field: u64,
    gap_onset: Option<u64>,
}

#[derive(Default)]
struct History {
    samples: VecDeque<Sample>,
    last_delivered: Option<u64>,
    last_start_delivered: Option<u64>,
    deliveries: usize,
    audible: bool,
    blank: usize,
    recent_blank_run: usize,
    unbroken_lit_fields: usize,
    blank_tolerant_lit_fields: usize,
    letterbox_lit_fields: usize,
    letterbox_blank_run: usize,
    dialogue_band_lit_fields: usize,
    dialogue_band_blank_run: usize,
    dark_cinematic_lit_fields: usize,
    dark_cinematic_blank_run: usize,
    last_visual: Option<visual::FrameVisualSummary>,
    clean_b_delivered: bool,
    unpolled: usize,
    last_gap: Option<u64>,
    gap_blank: usize,
    last_si: Option<u64>,
    cadence: Option<u64>,
    cadence_changed: bool,
    unbroken_lit_motion: usize,
    settled_after_motion: bool,
    settled_static: usize,
    si_steady: Option<u64>,
    si_steady_runs: usize,
    si_burst_at: Option<u64>,
    si_post_burst_steady: usize,
    last_audio_sample: Option<(u64, u64, u64)>,
    audio_active_fields: u64,
    audio_silent_fields: u64,
    ever_had_audio_nonzero: bool,
    audio_drop_watch: Option<AudioDropWatch>,
    start_gap_watch: Option<StartGapWatch>,
    attract_watch: Option<AttractWatch>,
    samples_since_shoulder: usize,
    shoulder_has_fired: bool,
    pre_tap: BTreeSet<u64>,
    since_tap: BTreeSet<u64>,
}

pub(super) struct Recovery {
    rules: Rules,
    poll_window_fields: u64,
    history: History,
    phase: Phase,
    interventions_used: usize,
    cooldown_until: u64,
    prompt_used: bool,
    early_start_used: bool,
    cutscene_b_used: bool,
    letterbox_skip_used: bool,
    cutscene_from_letterbox_trigger: bool,
    cutscene_started_letterbox: bool,
    cutscene_pre_visual: Option<visual::FrameVisualSummary>,
    attract_followups_used: usize,
    menu_exit_attempts: usize,
    current_menu_alt: bool,
    menu_b_pre_visual: Option<visual::FrameVisualSummary>,
    menu_b_had_blank: bool,
    relight_pending: bool,
    pending_resume_from_nudge: bool,
    pending_audio_resume_from_nudge: bool,
    harmful_start_latched: bool,
}

impl Recovery {
    pub(super) fn new(rules: Rules, poll_window_fields: u64) -> Self {
        Self {
            rules,
            poll_window_fields,
            history: History::default(),
            phase: Phase::Watching,
            interventions_used: 0,
            cooldown_until: 0,
            prompt_used: false,
            early_start_used: false,
            cutscene_b_used: false,
            letterbox_skip_used: false,
            cutscene_from_letterbox_trigger: false,
            cutscene_started_letterbox: false,
            cutscene_pre_visual: None,
            attract_followups_used: 0,
            menu_exit_attempts: 0,
            current_menu_alt: false,
            menu_b_pre_visual: None,
            menu_b_had_blank: false,
            relight_pending: false,
            pending_resume_from_nudge: false,
            pending_audio_resume_from_nudge: false,
            harmful_start_latched: false,
        }
    }

    pub(super) fn harmful_start_latched(&self) -> bool {
        self.harmful_start_latched
    }

    fn enter_taps(&mut self, reason: Reason, next: u64) {
        self.history.since_tap.clear();
        self.phase = Phase::Taps {
            reason,
            next,
            index: 0,
        };
    }

    fn finish_intervention(&mut self, now: u64, count: bool) {
        self.relight_pending = false;
        self.pending_resume_from_nudge = false;
        self.pending_audio_resume_from_nudge = false;
        self.menu_b_pre_visual = None;
        self.menu_b_had_blank = false;
        self.cutscene_from_letterbox_trigger = false;
        self.cutscene_started_letterbox = false;
        self.cutscene_pre_visual = None;
        self.history.pre_tap.clear();
        self.history.since_tap.clear();
        if count {
            self.interventions_used += 1;
        }
        let budget_done = self.interventions_used >= self.rules.max_interventions;
        let cutscene_pending = (self.rules.cutscene_b_at > 0 && !self.cutscene_b_used)
            || (self.rules.cutscene_letterbox_min_fields > 0 && !self.letterbox_skip_used);
        let attract_pending = self.rules.attract_followup_enabled
            && self.attract_followups_used < self.rules.attract_followup_max
            && now < ATTRACT_FOLLOWUP_CUTOFF;
        if budget_done
            && !cutscene_pending
            && !attract_pending
            && !self.rules.suppress_harmful_wander_start
        {
            self.phase = Phase::Done;
        } else {
            self.phase = Phase::Watching;
            if count && self.rules.intervention_cooldown > 0 {
                self.cooldown_until = now.saturating_add(self.rules.intervention_cooldown);
            }
        }
    }

    fn cancel_without_firing(&mut self) {
        self.relight_pending = false;
        self.pending_resume_from_nudge = false;
        self.pending_audio_resume_from_nudge = false;
        self.menu_b_pre_visual = None;
        self.menu_b_had_blank = false;
        self.cutscene_from_letterbox_trigger = false;
        self.cutscene_started_letterbox = false;
        self.cutscene_pre_visual = None;
        self.history.pre_tap.clear();
        self.history.since_tap.clear();
        if self.rules.max_interventions == 1
            && self.rules.cutscene_b_at == 0
            && self.rules.cutscene_letterbox_min_fields == 0
            && !self.rules.attract_followup_enabled
            && !self.rules.suppress_harmful_wander_start
        {
            self.phase = Phase::Done;
        } else {
            self.phase = Phase::Watching;
        }
    }

    pub(super) fn suppress_wander_start(&self, waiting: bool) -> bool {
        let r = &self.rules;
        if !r.suppress_harmful_wander_start || !self.harmful_start_latched || waiting {
            return false;
        }
        let n = r.pause_window;
        if self.history.samples.len() < n {
            return false;
        }
        let start = self.history.samples.len() - n;
        let recent_uniq = self
            .history
            .samples
            .range(start..)
            .filter_map(|s| s.lit)
            .collect::<BTreeSet<_>>()
            .len();
        if recent_uniq <= r.menu_max_frames {
            return false;
        }
        if self.history.ever_had_audio_nonzero
            && self.history.audio_silent_fields >= r.start_suppress_quiet_release_fields
        {
            return false;
        }
        true
    }

    pub(super) fn observe(&mut self, field: u64, obs: FieldObservation, hold: Option<Hold>, wander: u64) {
        let now = field + 1;
        if matches!(self.phase, Phase::Done) {
            return;
        }
        let can_attract_followup = self.rules.attract_followup_enabled
            && !self.harmful_start_latched
            && self.attract_followups_used < self.rules.attract_followup_max
            && now < ATTRACT_FOLLOWUP_CUTOFF;
        let (gap, blank, prev_blank_run, audio_step, gap_triggered) = self.history.record(
            field,
            now,
            obs,
            hold,
            wander,
            &self.rules,
            can_attract_followup,
        );
        if gap_triggered && self.rules.suppress_harmful_wander_start {
            self.harmful_start_latched = true;
        }
        if self.harmful_start_latched {
            self.history.attract_watch = None;
        }

        let r = &self.rules;
        match self.phase {
            Phase::Watching => {}
            Phase::Fading { until } => {
                if now >= until {
                    self.history.blank = 0;
                    self.finish_intervention(now, true);
                } else if obs.polled && obs.lit_hash.is_some() {
                    self.history.pre_tap.clear();
                    self.relight_pending = false;
                    self.enter_taps(Reason::Skip, now);
                }
                return;
            }
            Phase::Rest { until, reason } => {
                if reason == Some(Reason::Resume) && r.suppress_harmful_wander_start {
                    if let Some(hash) = obs.lit_hash {
                        if !self.history.pre_tap.contains(&hash) {
                            self.history.since_tap.insert(hash);
                        }
                    }
                }
                if now >= until {
                    if reason == Some(Reason::Resume)
                        && r.suppress_harmful_wander_start
                        && self.pending_resume_from_nudge
                        && self.history.since_tap.len() >= r.cancel_frames
                    {
                        self.harmful_start_latched = true;
                    }
                    let count =
                        !matches!(reason, Some(Reason::CutsceneSkip | Reason::AttractFollowUp));
                    self.finish_intervention(now, count);
                }
                return;
            }
            Phase::Taps { reason, next, index } => {
                if reason == Reason::EarlyStart && now >= r.early_start_cutoff {
                    self.cancel_without_firing();
                    return;
                }
                if reason == Reason::AttractFollowUp && index == 0 {
                    if now >= ATTRACT_FOLLOWUP_CUTOFF
                        || !matches!(self.history.attract_watch, Some(AttractWatch::Settling { .. }))
                    {
                        self.history.attract_watch = None;
                        self.cancel_without_firing();
                        return;
                    }
                }
                if reason == Reason::CutsceneSkip && index == 0 {
                    let expired = if self.cutscene_from_letterbox_trigger {
                        now >= r.cutscene_letterbox_until
                    } else {
                        now > r.cutscene_b_until
                    };
                    if expired {
                        self.cancel_without_firing();
                        return;
                    }
                }
                if reason == Reason::AudioResume && index == 0 {
                    if audio_step.is_some_and(|(aud_delta, ai_delta)| aud_delta > 0 || ai_delta == 0)
                    {
                        self.cancel_without_firing();
                        return;
                    }
                }
                if reason == Reason::Skip && self.relight_pending && index == 0 {
                    if audio_step.is_some_and(|(aud_delta, _)| aud_delta > 0) {
                        self.cancel_without_firing();
                        return;
                    }
                }
                if reason == Reason::MenuExit && index == 1 && r.menu_b_noop_vertical_sweep {
                    if obs.lit_hash.is_none() {
                        self.menu_b_had_blank = true;
                    }
                    if now >= next {
                        if let (Some(pre_b), Some(cur)) =
                            (self.menu_b_pre_visual, self.history.last_visual)
                        {
                            let is_cut = visual::scene_cut_tiles(
                                &pre_b,
                                &cur,
                                visual::SCENE_CUT_TILE_L1,
                            ) >= 24;
                            let changed = visual::changed_tile_count(
                                &pre_b,
                                &cur,
                                visual::STATIC_TILE_MAX_L1,
                            );
                            if !self.menu_b_had_blank && !is_cut && changed <= 2 {
                                self.menu_b_pre_visual = None;
                                self.phase = Phase::MenuSweep(MenuSweep::new(cur, next));
                                return;
                            }
                        }
                    }
                }
                if index > 0 {
                    if let Some(hash) = obs.lit_hash {
                        if !self.history.pre_tap.contains(&hash) {
                            self.history.since_tap.insert(hash);
                        }
                    }
                }
                let cancelled_by_motion = if reason == Reason::CutsceneSkip
                    && !r.cutscene_skip_taps.is_empty()
                {
                    if index == 0 {
                        false
                    } else {
                        let letterbox_cleared = self.cutscene_started_letterbox
                            && obs.lit_hash.is_some()
                            && obs
                                .visual
                                .is_some_and(|v| !visual::is_letterbox_cutscene(&v));
                        let fade_started = self.history.recent_blank_run >= 10;
                        let scene_cut = self
                            .cutscene_pre_visual
                            .zip(obs.visual)
                            .is_some_and(|(pre, cur)| {
                                visual::scene_cut_tiles(&pre, &cur, visual::SCENE_CUT_TILE_L1)
                                    >= 32
                            });
                        letterbox_cleared || fade_started || scene_cut
                    }
                } else {
                    index > 0 && self.history.since_tap.len() >= r.cancel_frames
                };
                let timed_out = now.saturating_sub(next) >= r.fade_fields as u64;
                if cancelled_by_motion || timed_out {
                    if index > 0 {
                        if reason == Reason::Resume
                            && cancelled_by_motion
                            && r.suppress_harmful_wander_start
                            && self.pending_resume_from_nudge
                        {
                            self.harmful_start_latched = true;
                        }
                        let count = !matches!(reason, Reason::CutsceneSkip | Reason::AttractFollowUp);
                        self.finish_intervention(now, count);
                    } else {
                        if reason == Reason::AttractFollowUp {
                            self.history.attract_watch = None;
                        }
                        self.cancel_without_firing();
                    }
                }
                return;
            }
            Phase::MenuSweep(mut sweep) => {
                let left_via_fade = obs.lit_hash.is_none() && self.history.recent_blank_run >= 4;
                let left_via_cut = obs.visual.is_some_and(|cur| {
                    visual::scene_cut_tiles(&sweep.backdrop, &cur, visual::SCENE_CUT_TILE_L1) >= 24
                });
                let timed_out = now.saturating_sub(sweep.next) >= r.fade_fields as u64;
                if left_via_fade || left_via_cut || timed_out {
                    self.finish_intervention(now, true);
                    return;
                }
                if sweep.awaiting_eval && now >= sweep.next {
                    sweep.awaiting_eval = false;
                    let stats = sweep.pre_step_visual.zip(self.history.last_visual).and_then(
                        |(pre, cur)| visual::changed_y_stats(&pre, &cur, visual::STATIC_TILE_MAX_L1),
                    );
                    match sweep.stage {
                        SweepStage::Down => {
                            if let Some(st) = stats {
                                sweep.zero_change_streak = 0;
                                let span = st.max_row.saturating_sub(st.min_row);
                                let wrapped = sweep.extreme_centroid_y.is_some_and(|max_cy| {
                                    max_cy >= st.centroid_y_x10.saturating_add(20)
                                        || (span >= 3
                                            && max_cy >= st.centroid_y_x10.saturating_add(12))
                                });
                                if wrapped {
                                    sweep.stage = SweepStage::StepBackToBottom;
                                } else {
                                    sweep.extreme_centroid_y = Some(
                                        sweep
                                            .extreme_centroid_y
                                            .map_or(st.centroid_y_x10, |m| m.max(st.centroid_y_x10)),
                                    );
                                    if sweep.steps_in_stage >= r.menu_vertical_sweep_max_steps {
                                        sweep.stage = SweepStage::ConfirmBottom(0);
                                    }
                                }
                            } else {
                                sweep.zero_change_streak = sweep.zero_change_streak.saturating_add(1);
                                if sweep.zero_change_streak >= 2
                                    || sweep.steps_in_stage >= r.menu_vertical_sweep_max_steps
                                {
                                    sweep.stage = SweepStage::ConfirmBottom(0);
                                }
                            }
                        }
                        SweepStage::StepBackToBottom => {
                            sweep.stage = SweepStage::ConfirmBottom(0);
                        }
                        SweepStage::ConfirmBottom(0) => {
                            sweep.stage = SweepStage::ConfirmBottom(1);
                        }
                        SweepStage::ConfirmBottom(_) => {
                            sweep.stage = SweepStage::Up;
                            sweep.steps_in_stage = 0;
                            sweep.zero_change_streak = 0;
                            sweep.extreme_centroid_y = None;
                        }
                        SweepStage::Up => {
                            if let Some(st) = stats {
                                sweep.zero_change_streak = 0;
                                let span = st.max_row.saturating_sub(st.min_row);
                                let wrapped = sweep.extreme_centroid_y.is_some_and(|min_cy| {
                                    st.centroid_y_x10 >= min_cy.saturating_add(20)
                                        || (span >= 3
                                            && st.centroid_y_x10 >= min_cy.saturating_add(12))
                                });
                                if wrapped {
                                    sweep.stage = SweepStage::StepBackToTop;
                                } else {
                                    sweep.extreme_centroid_y = Some(
                                        sweep
                                            .extreme_centroid_y
                                            .map_or(st.centroid_y_x10, |m| m.min(st.centroid_y_x10)),
                                    );
                                    if sweep.steps_in_stage >= r.menu_vertical_sweep_max_steps {
                                        sweep.stage = SweepStage::ConfirmTop(0);
                                    }
                                }
                            } else {
                                sweep.zero_change_streak = sweep.zero_change_streak.saturating_add(1);
                                if sweep.zero_change_streak >= 2
                                    || sweep.steps_in_stage >= r.menu_vertical_sweep_max_steps
                                {
                                    sweep.stage = SweepStage::ConfirmTop(0);
                                }
                            }
                        }
                        SweepStage::StepBackToTop => {
                            sweep.stage = SweepStage::ConfirmTop(0);
                        }
                        SweepStage::ConfirmTop(0) => {
                            sweep.stage = SweepStage::ConfirmTop(1);
                        }
                        SweepStage::ConfirmTop(_) | SweepStage::Done => {
                            sweep.stage = SweepStage::Done;
                        }
                    }
                }
                if sweep.stage == SweepStage::Done {
                    self.finish_intervention(now, true);
                } else {
                    self.phase = Phase::MenuSweep(sweep);
                }
                return;
            }
            Phase::Done => return,
        }

        if r.attract_followup_enabled
            && !self.harmful_start_latched
            && self.attract_followups_used < r.attract_followup_max
            && now < ATTRACT_FOLLOWUP_CUTOFF
        {
            if let Some(AttractWatch::Settling { fire_at, .. }) = self.history.attract_watch {
                if now >= fire_at {
                    if obs.polled && obs.lit_hash.is_some() {
                        // Keep `attract_watch` active until actual dispatch in `action()` so a
                        // second scene cut, audio drop, or pause collapse while queued still cancels.
                        self.history.pre_tap.clear();
                        self.enter_taps(Reason::AttractFollowUp, now);
                        return;
                    } else if now > fire_at.saturating_add(30) {
                        self.history.attract_watch = None;
                    }
                }
            }
        }

        let h = &mut self.history;
        if h.deliveries < r.min_deliveries {
            return;
        }

        let budget_ready = self.interventions_used < r.max_interventions && now >= self.cooldown_until;
        let reason = if budget_ready
            && !self.prompt_used
            && now == r.prompt_at
            && !h.audible
            && h.cadence.is_some()
            && !h.cadence_changed
            && h.samples.iter().all(|s| s.lit.is_some())
            && (h.samples.iter().all(|s| s.changed) || h.samples.iter().all(|s| !s.changed))
            && h.samples.iter().filter(|s| s.polled).count() >= r.window / 2
        {
            self.prompt_used = true;
            Reason::Prompt
        } else if now < wander {
            return;
        } else if budget_ready && h.blank >= r.fade_fields && obs.polled {
            self.phase = Phase::Fading {
                until: now + r.fade_fields as u64,
            };
            return;
        } else if budget_ready && obs.polled && gap >= r.poll_gap && blank >= r.gap_blank {
            let previous = h.last_gap.replace(now);
            if !previous.is_some_and(|last| now - last <= r.gap_pair_within) {
                return;
            }
            // Let the guest finish loading before the next wander input.
            self.phase = Phase::Rest {
                until: now + r.settle_fields,
                reason: None,
            };
            return;
        } else if budget_ready
            && r.relight_start_min_blank > 0
            && obs.lit_hash.is_some()
            && prev_blank_run >= r.relight_start_min_blank
            && prev_blank_run < r.fade_fields
            && h.audio_silent_fields >= r.relight_start_silence_fields
        {
            self.relight_pending = true;
            h.pre_tap.clear();
            let settle_until = now + r.relight_start_settle;
            self.enter_taps(Reason::Skip, settle_until);
            return;
        } else if budget_ready && !self.early_start_used && h.early_start(now, obs.polled, r) {
            self.early_start_used = true;
            Reason::EarlyStart
        } else if let Some(from_nudge) =
            budget_ready.then(|| h.paused(r, self.poll_window_fields)).flatten()
        {
            self.pending_resume_from_nudge = from_nudge;
            Reason::Resume
        } else if budget_ready && h.audio_dropped(obs, r) {
            let from_nudge = h.audio_drop_watch.is_some_and(|w| w.from_nudge);
            h.audio_drop_watch = None;
            self.pending_audio_resume_from_nudge = from_nudge;
            Reason::AudioResume
        } else if budget_ready && now.is_multiple_of(r.check_every) {
            let menu_or_shoulder = if r.shoulder_before_spatial_menu {
                h.hash_menu(r, self.poll_window_fields)
                    .or_else(|| h.selection_confirm(r))
                    .or_else(|| h.shoulder(r))
                    .or_else(|| h.spatial_menu(r, self.poll_window_fields))
            } else {
                h.hash_menu(r, self.poll_window_fields)
                    .or_else(|| h.spatial_menu(r, self.poll_window_fields))
                    .or_else(|| h.selection_confirm(r))
                    .or_else(|| h.shoulder(r))
            };
            if let Some(reason) = menu_or_shoulder {
                reason
            } else if self.letterbox_cutscene_ready(now, obs) {
                self.letterbox_skip_used = true;
                self.cutscene_from_letterbox_trigger = true;
                self.cutscene_started_letterbox = true;
                self.cutscene_pre_visual = self.history.last_visual;
                Reason::CutsceneSkip
            } else if self.cutscene_b_ready(now, obs) {
                self.cutscene_b_used = true;
                self.cutscene_from_letterbox_trigger = false;
                let visual_skip = !r.cutscene_skip_taps.is_empty();
                self.cutscene_started_letterbox =
                    visual_skip && obs.visual.is_some_and(|v| visual::is_letterbox_cutscene(&v));
                self.cutscene_pre_visual = visual_skip.then_some(self.history.last_visual).flatten();
                Reason::CutsceneSkip
            } else {
                return;
            }
        } else if self.letterbox_cutscene_ready(now, obs) {
            self.letterbox_skip_used = true;
            self.cutscene_from_letterbox_trigger = true;
            self.cutscene_started_letterbox = true;
            self.cutscene_pre_visual = self.history.last_visual;
            Reason::CutsceneSkip
        } else if self.cutscene_b_ready(now, obs) {
            self.cutscene_b_used = true;
            self.cutscene_from_letterbox_trigger = false;
            let visual_skip = !r.cutscene_skip_taps.is_empty();
            self.cutscene_started_letterbox =
                visual_skip && obs.visual.is_some_and(|v| visual::is_letterbox_cutscene(&v));
            self.cutscene_pre_visual = visual_skip.then_some(self.history.last_visual).flatten();
            Reason::CutsceneSkip
        } else {
            return;
        };

        let h = &mut self.history;
        if reason == Reason::Shoulder {
            let start = h.samples.len().saturating_sub(r.shoulder_loop_window);
            h.pre_tap = h.samples.range(start..).filter_map(|s| s.lit).collect();
        } else if reason == Reason::Resume && r.pause_collapse_min_pre > 0 {
            let start = h.samples.len().saturating_sub(r.pause_window);
            h.pre_tap = h.samples.range(start..).filter_map(|s| s.lit).collect();
        } else if reason == Reason::MenuExit && r.menu_window > 0 {
            let start = h.samples.len().saturating_sub(r.menu_window);
            h.pre_tap = h.samples.range(start..).filter_map(|s| s.lit).collect();
        } else {
            h.pre_tap.clear();
        }
        if reason == Reason::MenuExit {
            self.current_menu_alt =
                !r.menu_taps_alt.is_empty() && !self.menu_exit_attempts.is_multiple_of(2);
        }
        self.enter_taps(reason, now);
    }

    fn letterbox_cutscene_ready(&self, now: u64, obs: FieldObservation) -> bool {
        let r = &self.rules;
        r.cutscene_letterbox_min_fields > 0
            && !self.letterbox_skip_used
            && now >= r.cutscene_letterbox_from
            && now < r.cutscene_letterbox_until
            && obs.polled
            && obs.lit_hash.is_some()
            && self.history.letterbox_lit_fields >= r.cutscene_letterbox_min_fields
    }

    fn cutscene_b_ready(&self, now: u64, obs: FieldObservation) -> bool {
        let r = &self.rules;
        if r.cutscene_visual_gate {
            return r.cutscene_b_at > 0
                && !self.cutscene_b_used
                && !self.letterbox_skip_used
                && now >= r.cutscene_b_at
                && now <= r.cutscene_b_until
                && obs.polled
                && obs.lit_hash.is_some()
                && self.history.blank_tolerant_lit_fields >= r.cutscene_b_min_lit
                && (self.history.letterbox_lit_fields >= 60
                    || self.history.dialogue_band_lit_fields >= 120
                    || (self.history.dark_cinematic_lit_fields >= 180
                        && self.history.recent_changed_count(180) >= 30));
        }
        let lit_count = if r.cutscene_max_blank_gap > 0 {
            self.history.blank_tolerant_lit_fields
        } else {
            self.history.unbroken_lit_fields
        };
        r.cutscene_b_at > 0
            && !self.cutscene_b_used
            && !self.history.clean_b_delivered
            && now >= r.cutscene_b_at
            && now <= r.cutscene_b_until
            && obs.polled
            && lit_count >= r.cutscene_b_min_lit
    }

    pub(super) fn action(&mut self, field: u64, tap_fields: u64) -> Action {
        if let Phase::MenuSweep(sweep) = &mut self.phase {
            if field < sweep.next {
                return Action::Wait;
            }
            let btn = match sweep.stage {
                SweepStage::Down => DDOWN_MASK,
                SweepStage::StepBackToBottom => DUP_MASK,
                SweepStage::ConfirmBottom(0) => START_MASK,
                SweepStage::ConfirmBottom(_) => A_MASK,
                SweepStage::Up => DUP_MASK,
                SweepStage::StepBackToTop => DDOWN_MASK,
                SweepStage::ConfirmTop(0) => START_MASK,
                SweepStage::ConfirmTop(_) => A_MASK,
                SweepStage::Done => {
                    self.finish_intervention(field, true);
                    return Action::Explore;
                }
            };
            sweep.pre_step_visual = self.history.last_visual;
            sweep.awaiting_eval = true;
            if matches!(sweep.stage, SweepStage::Down | SweepStage::Up) {
                sweep.steps_in_stage += 1;
            }
            sweep.next = field + self.rules.menu_sweep_tap_spacing;
            return Action::Tap(btn, Reason::MenuExit);
        }
        let (reason, next, index) = match &mut self.phase {
            Phase::Watching | Phase::Done => return Action::Explore,
            Phase::Fading { .. } | Phase::Rest { .. } => return Action::Wait,
            Phase::Taps { reason, next, index } => (reason, next, index),
            Phase::MenuSweep(_) => unreachable!("handled above"),
        };
        let r = &self.rules;
        if *reason == Reason::EarlyStart && field.saturating_add(tap_fields) >= r.early_start_cutoff
        {
            self.cancel_without_firing();
            return Action::Explore;
        }
        if *reason == Reason::AttractFollowUp && *index == 0 {
            if field.saturating_add(tap_fields) >= ATTRACT_FOLLOWUP_CUTOFF
                || self.harmful_start_latched
                || !matches!(self.history.attract_watch, Some(AttractWatch::Settling { .. }))
            {
                self.history.attract_watch = None;
                self.cancel_without_firing();
                return Action::Explore;
            }
        }
        if *reason == Reason::CutsceneSkip && *index == 0 {
            let expired = if self.cutscene_from_letterbox_trigger {
                field >= r.cutscene_letterbox_until
            } else {
                field > r.cutscene_b_until
            };
            if expired {
                self.cancel_without_firing();
                return Action::Explore;
            }
        }
        if field < *next {
            return Action::Wait;
        }
        let taps = match reason {
            Reason::Prompt => std::slice::from_ref(&r.prompt_tap),
            Reason::MenuExit => {
                if self.current_menu_alt {
                    &r.menu_taps_alt[..]
                } else {
                    &r.menu_taps[..]
                }
            }
            Reason::ConfirmSelection => &r.selection_taps[..],
            Reason::Shoulder => &r.shoulder_taps[..],
            Reason::Resume => {
                if !r.pause_resume_taps.is_empty() {
                    &r.pause_resume_taps[..]
                } else {
                    std::slice::from_ref(&r.skip_tap)
                }
            }
            Reason::CutsceneSkip => {
                if !r.cutscene_skip_taps.is_empty() {
                    &r.cutscene_skip_taps[..]
                } else {
                    std::slice::from_ref(&r.cutscene_b_tap)
                }
            }
            Reason::EarlyStart | Reason::AudioResume | Reason::Skip | Reason::AttractFollowUp => {
                std::slice::from_ref(&r.skip_tap)
            }
            _ => unreachable!("not a recovery tap"),
        };
        if *reason == Reason::CutsceneSkip && !r.cutscene_skip_taps.is_empty() {
            while *index < taps.len() && taps[*index].0 == START_MASK && self.harmful_start_latched
            {
                *index += 1;
            }
            if *index >= taps.len() {
                self.finish_intervention(field, false);
                return Action::Explore;
            }
        }
        let tap_reason = *reason;
        let btn = taps[*index].0;
        let action = Action::Tap(btn, tap_reason);
        self.history.since_tap.clear();
        if tap_reason == Reason::AudioResume
            && r.suppress_harmful_wander_start
            && self.pending_audio_resume_from_nudge
        {
            self.harmful_start_latched = true;
        }
        if tap_reason == Reason::Skip {
            self.relight_pending = false;
        }
        if tap_reason == Reason::AttractFollowUp {
            self.history.attract_watch = None;
            self.attract_followups_used += 1;
        }
        if tap_reason == Reason::MenuExit && *index == 0 {
            self.menu_exit_attempts += 1;
            if r.menu_b_noop_vertical_sweep && btn == B_MASK {
                self.menu_b_pre_visual = self.history.last_visual;
                self.menu_b_had_blank = false;
            } else {
                self.menu_b_pre_visual = None;
            }
        }
        *index += 1;
        *next = field + r.tap_spacing;
        if *index == taps.len() {
            self.phase = Phase::Rest {
                until: *next,
                reason: Some(tap_reason),
            };
        }
        action
    }
}

impl History {
    fn record(
        &mut self,
        field: u64,
        now: u64,
        obs: FieldObservation,
        hold: Option<Hold>,
        wander: u64,
        r: &Rules,
        can_attract_followup: bool,
    ) -> (usize, usize, usize, Option<(u64, u64)>, bool) {
        let mut gap_triggered = false;
        let delivered =
            hold.filter(|hold| obs.polled && self.last_delivered != Some(hold.from_field));
        if let Some(hold) = delivered {
            self.last_delivered = Some(hold.from_field);
            self.deliveries += 1;
            if hold.reason == Reason::Shoulder {
                self.shoulder_has_fired = true;
                self.samples_since_shoulder = 0;
            }
            if hold.pad.buttons == B_MASK && hold.pad.stick_x == 0 && hold.pad.stick_y == 0 {
                self.clean_b_delivered = true;
            }
            if hold.pad.buttons == r.skip_tap.0 && !is_explore_reason(hold.reason) {
                self.attract_watch = None;
            }
            if r.attract_followup_cancel_on_tap
                && matches!(hold.reason, Reason::Waiting | Reason::Nudge)
                && hold.pad.buttons != r.skip_tap.0
            {
                self.attract_watch = None;
            }
            if hold.pad.buttons == r.skip_tap.0 && is_explore_reason(hold.reason) {
                self.last_start_delivered = Some(now);
                if can_attract_followup
                    && matches!(hold.reason, Reason::Nudge | Reason::Waiting)
                {
                    if let Some(pre_v) = self.last_visual.or(obs.visual) {
                        let pre_start_uniq = if self.samples.len() >= r.pause_window {
                            let start = self.samples.len() - r.pause_window;
                            self.samples
                                .range(start..)
                                .filter_map(|s| s.lit)
                                .collect::<BTreeSet<_>>()
                                .len()
                        } else {
                            0
                        };
                        self.attract_watch = Some(AttractWatch::WatchingForCut {
                            start_field: now,
                            in_wander: hold.from_field >= wander,
                            pre_start_uniq,
                            audio_was_active: self.audio_active_fields >= r.audio_drop_pre_fields,
                            pre_visual: pre_v,
                            in_fade: false,
                            fade_len: 0,
                        });
                    }
                }
                if hold.from_field >= wander && self.audio_active_fields >= r.audio_drop_pre_fields
                {
                    self.audio_drop_watch = Some(AudioDropWatch {
                        start_field: now,
                        silence_started: false,
                        silent_fields: 0,
                        from_nudge: hold.reason == Reason::Nudge,
                    });
                }
                if r.suppress_harmful_wander_start
                    && r.start_gap_onset_window > 0
                    && r.start_gap_min_fields > 0
                    && hold.from_field >= wander
                    && hold.reason == Reason::Nudge
                    && self.samples.len() >= r.pause_window
                {
                    let start = self.samples.len() - r.pause_window;
                    let pre_uniq = self
                        .samples
                        .range(start..)
                        .filter_map(|s| s.lit)
                        .collect::<BTreeSet<_>>()
                        .len();
                    let pre_max_gap = max_unpolled_run(self.samples.range(start..));
                    if pre_uniq >= r.start_gap_min_pre_frames
                        && pre_max_gap < r.start_gap_onset_window as usize
                    {
                        self.start_gap_watch = Some(StartGapWatch {
                            start_field: field,
                            gap_onset: None,
                        });
                    }
                }
            }
        }

        if let Some(mut watch) = self.start_gap_watch {
            if !obs.polled {
                if watch.gap_onset.is_none() {
                    if field <= watch.start_field.saturating_add(r.start_gap_onset_window) {
                        watch.gap_onset = Some(field);
                        self.start_gap_watch = Some(watch);
                    } else {
                        self.start_gap_watch = None;
                    }
                }
            } else if let Some(onset) = watch.gap_onset {
                let completed_gap = field.saturating_sub(onset) as usize;
                if completed_gap >= r.start_gap_min_fields {
                    gap_triggered = true;
                    self.start_gap_watch = None;
                } else if field > watch.start_field.saturating_add(r.start_gap_onset_window) {
                    self.start_gap_watch = None;
                } else {
                    watch.gap_onset = None;
                    self.start_gap_watch = Some(watch);
                }
            } else if field > watch.start_field.saturating_add(r.start_gap_onset_window) {
                self.start_gap_watch = None;
            }
        }

        let prev_blank_run = self.recent_blank_run;
        self.recent_blank_run = if obs.lit_hash.is_none() {
            prev_blank_run + 1
        } else {
            0
        };
        self.unbroken_lit_fields = if obs.lit_hash.is_some() {
            self.unbroken_lit_fields.saturating_add(1)
        } else {
            0
        };
        if obs.lit_hash.is_some() {
            self.blank_tolerant_lit_fields = self.blank_tolerant_lit_fields.saturating_add(1);
            if let Some(v) = obs.visual {
                self.last_visual = Some(v);
                self.letterbox_blank_run = 0;
                if visual::is_letterbox_cutscene(&v) {
                    self.letterbox_lit_fields = self.letterbox_lit_fields.saturating_add(1);
                } else {
                    self.letterbox_lit_fields = 0;
                }
                self.dialogue_band_blank_run = 0;
                let prev_30 = self
                    .samples
                    .len()
                    .checked_sub(30)
                    .and_then(|i| self.samples[i].visual);
                let static_bottom = prev_30
                    .is_some_and(|pv| visual::bottom_row_static_tiles(&v, &pv, 10) >= 6);
                let dialogue_now = v.bot_band_bright_pct >= 2
                    && v.bot_band_bright_pct <= 45
                    && v.mid_dark_pct < 90
                    && (v.bot_band_dark_pct >= 40
                        || (v.bot_band_dark_pct >= 25 && static_bottom));
                if dialogue_now {
                    self.dialogue_band_lit_fields = self.dialogue_band_lit_fields.saturating_add(1);
                } else {
                    self.dialogue_band_lit_fields = 0;
                }
                self.dark_cinematic_blank_run = 0;
                if v.mid_dark_pct >= 75 {
                    self.dark_cinematic_lit_fields = self.dark_cinematic_lit_fields.saturating_add(1);
                } else {
                    self.dark_cinematic_lit_fields = 0;
                }
            } else {
                self.letterbox_lit_fields = 0;
                self.dialogue_band_lit_fields = 0;
                self.dark_cinematic_lit_fields = 0;
            }
        } else {
            if r.cutscene_max_blank_gap == 0 || self.recent_blank_run > r.cutscene_max_blank_gap {
                self.blank_tolerant_lit_fields = 0;
            }
            self.letterbox_blank_run += 1;
            if self.letterbox_blank_run > r.cutscene_max_blank_gap {
                self.letterbox_lit_fields = 0;
            }
            self.dialogue_band_blank_run += 1;
            if self.dialogue_band_blank_run > r.cutscene_max_blank_gap {
                self.dialogue_band_lit_fields = 0;
            }
            self.dark_cinematic_blank_run += 1;
            if self.dark_cinematic_blank_run > r.cutscene_max_blank_gap {
                self.dark_cinematic_lit_fields = 0;
            }
        }
        let next_unpolled = if obs.polled { 0 } else { self.unpolled + 1 };
        let lost_poll = if r.audio_drop_max_unpolled == 0 {
            !obs.polled
        } else {
            next_unpolled > r.audio_drop_max_unpolled
        };
        let long_blank = if r.audio_drop_max_blank == 0 {
            obs.lit_hash.is_none()
        } else {
            self.recent_blank_run >= r.audio_drop_max_blank
        };
        if lost_poll || long_blank {
            self.audio_drop_watch = None;
        }

        if self.samples.len() == r.window {
            self.samples.pop_front();
        }
        if self.shoulder_has_fired {
            self.samples_since_shoulder = self.samples_since_shoulder.saturating_add(1);
        }
        self.samples.push_back(Sample {
            lit: obs.lit_hash,
            visual: obs.visual,
            changed: obs.frame_changed,
            polled: obs.polled,
            delivered: delivered.map(|b| b.pad.buttons),
            delivered_in_wander: delivered.is_some_and(|b| b.from_field >= wander),
            delivered_wander_nudge: delivered
                .is_some_and(|b| b.from_field >= wander && b.reason == Reason::Nudge),
            delivered_from_recovery: delivered.is_some_and(|b| !is_explore_reason(b.reason)),
        });
        self.audible |= obs.audible;
        if obs.lit_hash.is_some() && obs.frame_changed {
            self.unbroken_lit_motion += 1;
            self.settled_after_motion = self.unbroken_lit_motion >= r.early_start_motion;
            self.settled_static = 0;
        } else if obs.lit_hash.is_some()
            && obs.polled
            && !obs.frame_changed
            && self.settled_after_motion
        {
            self.settled_static += 1;
            self.si_burst_at = None;
            self.si_post_burst_steady = 0;
        } else {
            self.unbroken_lit_motion = 0;
            self.settled_after_motion = false;
            self.settled_static = 0;
            self.si_steady = None;
            self.si_steady_runs = 0;
            self.si_burst_at = None;
            self.si_post_burst_steady = 0;
        }
        if let Some(total) = obs.si_total {
            // A change in bus traffic after a read may be the guest acting on input.
            if let Some(last) = self.last_si.replace(total) {
                let count = total.saturating_sub(last);
                if self.deliveries > 0 {
                    self.cadence_changed |=
                        self.cadence.replace(count).is_some_and(|old| old != count);
                }
                if now >= wander
                    && now <= r.early_start_until
                    && self.unbroken_lit_motion >= r.early_start_motion
                {
                    if self.si_burst_at.is_none() {
                        if count > 0 && self.si_steady == Some(count) {
                            self.si_steady_runs += 1;
                        } else if self.si_steady.is_some_and(|base| {
                            self.si_steady_runs >= r.early_start_steady_si
                                && count >= base.saturating_mul(2)
                        }) {
                            self.si_burst_at = Some(now);
                            self.si_post_burst_steady = 0;
                        } else {
                            self.si_steady = (count > 0).then_some(count);
                            self.si_steady_runs = usize::from(count > 0);
                        }
                    } else if self.si_steady == Some(count) {
                        self.si_post_burst_steady += 1;
                    } else {
                        self.si_post_burst_steady = 0;
                    }
                }
            }
        }
        let mut audio_step = None;
        if let (Some(aud), Some(ai)) = (obs.audio_nonzero_total, obs.ai_buffers_total) {
            if let Some((prev_now, prev_aud, prev_ai)) =
                self.last_audio_sample.replace((now, aud, ai))
            {
                let dt = now.saturating_sub(prev_now);
                let aud_delta = aud.saturating_sub(prev_aud);
                let ai_delta = ai.saturating_sub(prev_ai);
                audio_step = Some((aud_delta, ai_delta));
                if aud_delta > 0 {
                    self.ever_had_audio_nonzero = true;
                    self.audio_silent_fields = 0;
                    self.audio_active_fields = self.audio_active_fields.saturating_add(dt);
                    if let Some(watch) = self.audio_drop_watch {
                        if watch.silence_started
                            || now > watch.start_field.saturating_add(r.audio_drop_grace)
                        {
                            self.audio_drop_watch = None;
                        }
                    }
                } else if ai_delta > 0 {
                    self.audio_active_fields = 0;
                    self.audio_silent_fields = self.audio_silent_fields.saturating_add(dt);
                    if let Some(watch) = &mut self.audio_drop_watch {
                        let post_start = now.saturating_sub(prev_now.max(watch.start_field));
                        if !watch.silence_started {
                            if prev_now <= watch.start_field.saturating_add(r.audio_drop_grace) {
                                if post_start > 0 {
                                    watch.silence_started = true;
                                    watch.silent_fields = post_start;
                                }
                            } else {
                                self.audio_drop_watch = None;
                            }
                        } else {
                            watch.silent_fields = watch.silent_fields.saturating_add(post_start);
                        }
                    }
                } else {
                    self.audio_active_fields = 0;
                    self.audio_silent_fields = self.audio_silent_fields.saturating_add(dt);
                    self.audio_drop_watch = None;
                }
            } else if aud > 0 {
                self.ever_had_audio_nonzero = true;
                self.audio_active_fields = now;
                self.audio_silent_fields = 0;
            } else {
                self.audio_silent_fields = now;
            }
        }
        self.blank = if obs.polled && obs.lit_hash.is_none() {
            self.blank + 1
        } else {
            0
        };
        let gap = self.unpolled;
        let blank = self.gap_blank;
        self.gap_blank = if obs.polled {
            0
        } else {
            blank + usize::from(obs.lit_hash.is_none())
        };
        self.unpolled = next_unpolled;
        if let Some(watch) = self.attract_watch.take() {
            let next_watch = match watch {
                AttractWatch::WatchingForCut {
                    start_field,
                    in_wander,
                    pre_start_uniq,
                    audio_was_active,
                    pre_visual,
                    mut in_fade,
                    mut fade_len,
                } => {
                    let elapsed = now.saturating_sub(start_field);
                    if !can_attract_followup {
                        None
                    } else if obs.lit_hash.is_none() {
                        if elapsed <= 45 || in_fade {
                            in_fade = true;
                            fade_len += 1;
                            if fade_len <= 90 {
                                Some(AttractWatch::WatchingForCut {
                                    start_field,
                                    in_wander,
                                    pre_start_uniq,
                                    audio_was_active,
                                    pre_visual,
                                    in_fade,
                                    fade_len,
                                })
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else if in_fade && fade_len >= 10 {
                        obs.visual.map(|cur_v| AttractWatch::Settling {
                            cut_field: now,
                            fire_at: now.saturating_add(r.attract_followup_delay),
                            in_wander,
                            pre_start_uniq,
                            audio_was_active,
                            post_visual: cur_v,
                            post_hashes: obs.lit_hash.into_iter().collect(),
                        })
                    } else if (4..=45).contains(&elapsed) {
                        let cut_hit = !(in_wander && r.attract_followup_wander_requires_fade)
                            && obs.visual.is_some_and(|cur_v| {
                                visual::scene_cut_tiles(
                                    &pre_visual,
                                    &cur_v,
                                    visual::SCENE_CUT_TILE_L1,
                                ) >= r.attract_scene_cut_min_tiles
                            });
                        if cut_hit {
                            Some(AttractWatch::Settling {
                                cut_field: now,
                                fire_at: now.saturating_add(r.attract_followup_delay),
                                in_wander,
                                pre_start_uniq,
                                audio_was_active,
                                post_visual: obs.visual.expect("checked"),
                                post_hashes: obs.lit_hash.into_iter().collect(),
                            })
                        } else {
                            Some(AttractWatch::WatchingForCut {
                                start_field,
                                in_wander,
                                pre_start_uniq,
                                audio_was_active,
                                pre_visual,
                                in_fade: false,
                                fade_len: 0,
                            })
                        }
                    } else if elapsed < 4 {
                        Some(AttractWatch::WatchingForCut {
                            start_field,
                            in_wander,
                            pre_start_uniq,
                            audio_was_active,
                            pre_visual,
                            in_fade,
                            fade_len,
                        })
                    } else {
                        None
                    }
                }
                AttractWatch::Settling {
                    cut_field,
                    fire_at,
                    in_wander,
                    pre_start_uniq,
                    audio_was_active,
                    post_visual,
                    mut post_hashes,
                } => {
                    let audio_dropped = self
                        .audio_drop_watch
                        .is_some_and(|w| w.silence_started)
                        || (audio_was_active
                            && audio_step.is_some_and(|(aud_d, ai_d)| aud_d == 0 && ai_d > 0));
                    if let Some(h) = obs.lit_hash {
                        post_hashes.insert(h);
                    }
                    let pause_collapsed = in_wander
                        && r.pause_collapse_min_pre > 0
                        && pre_start_uniq >= r.pause_collapse_min_pre
                        && now >= cut_field.saturating_add(30)
                        && post_hashes.len() <= 1;
                    let second_cut = now >= cut_field.saturating_add(10)
                        && (self.recent_blank_run >= 4
                            || obs.visual.is_some_and(|cur_v| {
                                visual::scene_cut_tiles(
                                    &post_visual,
                                    &cur_v,
                                    visual::SCENE_CUT_TILE_L1,
                                ) >= r.attract_scene_cut_min_tiles
                            }));
                    if !can_attract_followup || audio_dropped || pause_collapsed || second_cut {
                        None
                    } else {
                        Some(AttractWatch::Settling {
                            cut_field,
                            fire_at,
                            in_wander,
                            pre_start_uniq,
                            audio_was_active,
                            post_visual,
                            post_hashes,
                        })
                    }
                }
            };
            self.attract_watch = next_watch;
        }
        (gap, blank, prev_blank_run, audio_step, gap_triggered)
    }

    fn recent_changed_count(&self, window: usize) -> usize {
        let start = self.samples.len().saturating_sub(window);
        self.samples.range(start..).filter(|s| s.changed).count()
    }

    fn early_start(&self, now: u64, polled: bool, r: &Rules) -> bool {
        if !polled
            || !(r.early_start_from..=r.early_start_until).contains(&now)
            || self
                .last_start_delivered
                .is_some_and(|last| now.saturating_sub(last) < r.early_start_cooldown)
        {
            return false;
        }
        if self.settled_after_motion && self.settled_static == r.early_start_static {
            return true;
        }
        self.unbroken_lit_motion >= r.early_start_motion
            && self.si_post_burst_steady >= 2
            && self
                .si_burst_at
                .is_some_and(|burst| self.last_start_delivered.is_none_or(|last| last < burst))
    }

    fn audio_dropped(&self, obs: FieldObservation, r: &Rules) -> bool {
        obs.polled
            && obs.lit_hash.is_some()
            && self
                .audio_drop_watch
                .is_some_and(|watch| watch.silence_started && watch.silent_fields >= r.audio_drop_silence)
    }

    fn paused(&self, r: &Rules, poll_window_fields: u64) -> Option<bool> {
        let n = r.pause_window;
        let start = self.samples.len().checked_sub(n + r.pause_grace)?;
        if start < n
            || self.samples[start].delivered != Some(r.skip_tap.0)
            || self.samples[start].delivered_from_recovery
        {
            return None;
        }
        if r.pause_collapse_min_pre == 0 {
            let last = self.samples.back().unwrap().lit;
            let matched = last.is_some()
                && self
                    .samples
                    .iter()
                    .rev()
                    .take(n)
                    .all(|s| s.polled && s.lit == last)
                && self
                    .samples
                    .range(start - n..start)
                    .filter_map(|s| s.lit)
                    .collect::<BTreeSet<_>>()
                    .len()
                    >= r.pause_min_frames;
            return matched.then_some(self.samples[start].delivered_wander_nudge);
        }
        if !self.samples[start].delivered_in_wander {
            return None;
        }
        let post_start = self.samples.len() - n;
        if !self.samples.range(post_start..).all(|s| s.lit.is_some()) {
            return None;
        }
        if max_unpolled_run(self.samples.range(post_start..)) > poll_window_fields as usize {
            return None;
        }
        let post_uniq = self
            .samples
            .range(post_start..)
            .filter_map(|s| s.lit)
            .collect::<BTreeSet<_>>()
            .len();
        if !(1..=r.pause_collapse_max_post).contains(&post_uniq) {
            return None;
        }
        let pre_uniq = self
            .samples
            .range(start - n..start)
            .filter_map(|s| s.lit)
            .collect::<BTreeSet<_>>()
            .len();
        (pre_uniq >= r.pause_collapse_min_pre)
            .then_some(self.samples[start].delivered_wander_nudge)
    }

    fn hash_menu(&self, r: &Rules, poll_window_fields: u64) -> Option<Reason> {
        let s = &self.samples;
        let mw = if r.menu_window == 0 { r.window } else { r.menu_window };
        if s.len() < mw {
            return None;
        }
        let start = s.len() - mw;
        if s.range(start..).filter(|s| s.delivered.is_some()).count() < r.min_deliveries {
            return None;
        }
        let all_lit = s.range(start..).all(|s| s.lit.is_some());
        let polled_ok = if r.menu_allow_sparse_poll {
            max_unpolled_run(s.range(start..)) <= poll_window_fields as usize
        } else {
            s.range(start..).all(|s| s.polled)
        };
        if !all_lit || !polled_ok {
            return None;
        }
        let frames = s
            .range(start..)
            .filter_map(|s| s.lit)
            .collect::<BTreeSet<_>>()
            .len();
        (2..=r.menu_max_frames)
            .contains(&frames)
            .then_some(Reason::MenuExit)
    }

    fn selection_confirm(&self, r: &Rules) -> Option<Reason> {
        let s = &self.samples;
        if s.len() < r.window || s.iter().filter(|s| s.delivered.is_some()).count() < r.min_deliveries {
            return None;
        }
        let blank = s.iter().filter(|s| s.lit.is_none()).count();
        let frames = s.iter().filter_map(|s| s.lit).collect::<BTreeSet<_>>().len();
        if (2..=r.selection_max_frames).contains(&frames)
            && (r.selection_blank..=r.window / 2).contains(&blank)
            && s.iter()
                .zip(s.iter().skip(1))
                .filter(|(a, b)| a.lit.is_some() && b.lit.is_none())
                .take(2)
                .count()
                == 2
        {
            Some(Reason::ConfirmSelection)
        } else {
            None
        }
    }

    fn spatial_menu(&self, r: &Rules, poll_window_fields: u64) -> Option<Reason> {
        if r.spatial_menu_min_static_tiles == 0 {
            return None;
        }
        let s = &self.samples;
        let mw = if r.menu_window == 0 { r.window } else { r.menu_window };
        if s.len() < mw {
            return None;
        }
        let start = s.len() - mw;
        if s.range(start..).filter(|s| s.delivered.is_some()).count() < r.min_deliveries {
            return None;
        }
        let all_lit = s.range(start..).all(|s| s.lit.is_some());
        let polled_ok = if r.menu_allow_sparse_poll {
            max_unpolled_run(s.range(start..)) <= poll_window_fields as usize
        } else {
            s.range(start..).all(|s| s.polled)
        };
        if !all_lit || !polled_ok {
            return None;
        }
        let frames = s
            .range(start..)
            .filter_map(|s| s.lit)
            .collect::<BTreeSet<_>>()
            .len();
        if frames < 2 {
            return None;
        }
        let ref_v = s[start].visual?;
        let mut moved = [false; visual::TILE_COUNT];
        let mut saw_check = false;
        let mut idx = start + 60;
        while idx < s.len() {
            if let Some(v) = s[idx].visual {
                saw_check = true;
                for (t, m) in moved.iter_mut().enumerate() {
                    if !*m && visual::tile_l1(ref_v.tiles[t], v.tiles[t]) > visual::STATIC_TILE_MAX_L1 {
                        *m = true;
                    }
                }
            }
            idx += 60;
        }
        if let Some(last_v) = s.back().and_then(|x| x.visual) {
            saw_check = true;
            for (t, m) in moved.iter_mut().enumerate() {
                if !*m && visual::tile_l1(ref_v.tiles[t], last_v.tiles[t]) > visual::STATIC_TILE_MAX_L1
                {
                    *m = true;
                }
            }
        }
        if saw_check && (moved.iter().filter(|&&m| !m).count() as u8) >= r.spatial_menu_min_static_tiles
        {
            Some(Reason::MenuExit)
        } else {
            None
        }
    }

    fn shoulder(&self, r: &Rules) -> Option<Reason> {
        let s = &self.samples;
        let w = r.shoulder_loop_window;
        if r.shoulder_reset_after_tap && self.shoulder_has_fired && self.samples_since_shoulder < w {
            return None;
        }
        if s.len() < w || s.iter().filter(|s| s.delivered.is_some()).count() < r.min_deliveries {
            return None;
        }
        let start = s.len() - w;
        if !s.range(start..).all(|s| s.polled && s.lit.is_some()) {
            return None;
        }
        let mut last_seen: HashMap<u64, usize> = HashMap::new();
        let mut by_lag: HashMap<usize, HashSet<u64>> = HashMap::new();
        for (idx, sample) in s.range(start..).enumerate() {
            let hash = sample.lit.expect("all lit");
            if let Some(prev) = last_seen.insert(hash, idx) {
                let lag = idx - prev;
                if (r.shoulder_loop_min_period..=r.shoulder_loop_max_period).contains(&lag) {
                    by_lag.entry(lag).or_default().insert(hash);
                }
            }
        }
        if last_seen.len() == 1
            || (last_seen.len() > r.menu_max_frames
                && by_lag
                    .values()
                    .any(|hashes| hashes.len() >= r.shoulder_loop_min_frames))
        {
            Some(Reason::Shoulder)
        } else {
            None
        }
    }
}
