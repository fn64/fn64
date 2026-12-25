use super::{button_mask, FieldObservation, Hold, PolicyError, Reason};
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "String")]
struct Button(u16);

impl TryFrom<String> for Button {
    type Error = PolicyError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        button_mask(&value).map(Self)
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Rules {
    pub attach_declared_pak: bool,
    min_deliveries: usize,
    prompt_at: u64,
    prompt_tap: Button,
    window: usize,
    check_every: u64,
    menu_max_frames: usize,
    menu_taps: Vec<Button>,
    selection_blank: usize,
    selection_max_frames: usize,
    selection_taps: Vec<Button>,
    shoulder_taps: Vec<Button>,
    shoulder_loop_window: usize,
    shoulder_loop_min_period: usize,
    shoulder_loop_max_period: usize,
    shoulder_loop_min_frames: usize,
    tap_spacing: u64,
    cancel_frames: usize,
    pause_window: usize,
    pause_min_frames: usize,
    pause_grace: usize,
    skip_tap: Button,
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
    fade_fields: usize,
    poll_gap: usize,
    gap_blank: usize,
    gap_pair_within: u64,
    settle_fields: u64,
}

impl Rules {
    pub(super) fn validate(&self, release: u64, tap: u64) -> Result<(), PolicyError> {
        if self.min_deliveries == 0
            || self.check_every == 0
            || self.window == 0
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

#[derive(Default)]
struct Sample {
    lit: Option<u64>,
    changed: bool,
    polled: bool,
    delivered: Option<u16>,
}

pub(super) enum Action {
    Explore,
    Wait,
    Tap(u16, Reason),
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
    },
    Taps {
        reason: Reason,
        next: u64,
        index: usize,
    },
    Done,
}

#[derive(Clone, Copy, Debug)]
struct AudioDropWatch {
    start_field: u64,
    silence_started: bool,
    silent_fields: u64,
}

#[derive(Default)]
struct History {
    samples: VecDeque<Sample>,
    last_delivered: Option<u64>,
    last_start_delivered: Option<u64>,
    deliveries: usize,
    audible: bool,
    blank: usize,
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
    audio_drop_watch: Option<AudioDropWatch>,
    pre_tap: BTreeSet<u64>,
    since_tap: BTreeSet<u64>,
}

pub(super) struct Recovery {
    rules: Rules,
    history: History,
    phase: Phase,
}

impl Recovery {
    pub(super) fn new(rules: Rules) -> Self {
        Self {
            rules,
            history: History::default(),
            phase: Phase::Watching,
        }
    }

    pub(super) fn observe(&mut self, field: u64, obs: FieldObservation, hold: Option<Hold>, wander: u64) {
        let now = field + 1;
        let r = &self.rules;
        let h = &mut self.history;
        match self.phase {
            Phase::Watching => {}
            Phase::Fading { until } => {
                if now >= until {
                    self.phase = Phase::Done;
                } else if obs.polled && obs.lit_hash.is_some() {
                    h.pre_tap.clear();
                    self.phase = Phase::Taps {
                        reason: Reason::Skip,
                        next: now,
                        index: 0,
                    };
                }
                return;
            }
            Phase::Rest { until } => {
                if now >= until {
                    self.phase = Phase::Done;
                }
                return;
            }
            Phase::Taps { reason, next, index } => {
                if reason == Reason::EarlyStart && now >= r.early_start_cutoff {
                    self.phase = Phase::Done;
                    return;
                }
                if reason == Reason::AudioResume && index == 0 {
                    if let (Some(aud), Some(ai)) = (obs.audio_nonzero_total, obs.ai_buffers_total) {
                        if let Some((_, prev_aud, prev_ai)) = h.last_audio_sample.replace((now, aud, ai)) {
                            if aud.saturating_sub(prev_aud) > 0 || ai.saturating_sub(prev_ai) == 0 {
                                self.phase = Phase::Done;
                                return;
                            }
                        }
                    }
                }
                if index > 0 {
                    if let Some(hash) = obs.lit_hash {
                        if reason != Reason::Shoulder || !h.pre_tap.contains(&hash) {
                            h.since_tap.insert(hash);
                        }
                    }
                }
                if h.since_tap.len() >= r.cancel_frames || now.saturating_sub(next) >= r.fade_fields as u64 {
                    self.phase = Phase::Done;
                }
                return;
            }
            Phase::Done => return,
        }
        let delivered = hold.filter(|hold| obs.polled && h.last_delivered != Some(hold.from_field));
        if let Some(hold) = delivered {
            h.last_delivered = Some(hold.from_field);
            h.deliveries += 1;
            if hold.pad.buttons == r.skip_tap.0 {
                h.last_start_delivered = Some(now);
                if hold.from_field >= wander && h.audio_active_fields >= r.audio_drop_pre_fields {
                    h.audio_drop_watch = Some(AudioDropWatch {
                        start_field: now,
                        silence_started: false,
                        silent_fields: 0,
                    });
                }
            }
        }
        if !obs.polled || obs.lit_hash.is_none() {
            h.audio_drop_watch = None;
        }
        if h.samples.len() == r.window {
            h.samples.pop_front();
        }
        h.samples.push_back(Sample {
            lit: obs.lit_hash,
            changed: obs.frame_changed,
            polled: obs.polled,
            delivered: delivered.map(|b| b.pad.buttons),
        });
        h.audible |= obs.audible;
        if obs.lit_hash.is_some() && obs.frame_changed {
            h.unbroken_lit_motion += 1;
            h.settled_after_motion = h.unbroken_lit_motion >= r.early_start_motion;
            h.settled_static = 0;
        } else if obs.lit_hash.is_some() && obs.polled && !obs.frame_changed && h.settled_after_motion {
            h.settled_static += 1;
            h.si_burst_at = None;
            h.si_post_burst_steady = 0;
        } else {
            h.unbroken_lit_motion = 0;
            h.settled_after_motion = false;
            h.settled_static = 0;
            h.si_steady = None;
            h.si_steady_runs = 0;
            h.si_burst_at = None;
            h.si_post_burst_steady = 0;
        }
        if let Some(total) = obs.si_total {
            // A change in bus traffic after a read may be the guest acting on input.
            if let Some(last) = h.last_si.replace(total) {
                let count = total.saturating_sub(last);
                if h.deliveries > 0 {
                    h.cadence_changed |= h.cadence.replace(count).is_some_and(|old| old != count);
                }
                if now >= wander && now <= r.early_start_until && h.unbroken_lit_motion >= r.early_start_motion {
                    if h.si_burst_at.is_none() {
                        if count > 0 && h.si_steady == Some(count) {
                            h.si_steady_runs += 1;
                        } else if h
                            .si_steady
                            .is_some_and(|base| h.si_steady_runs >= r.early_start_steady_si && count >= base.saturating_mul(2))
                        {
                            h.si_burst_at = Some(now);
                            h.si_post_burst_steady = 0;
                        } else {
                            h.si_steady = (count > 0).then_some(count);
                            h.si_steady_runs = usize::from(count > 0);
                        }
                    } else if h.si_steady == Some(count) {
                        h.si_post_burst_steady += 1;
                    } else {
                        h.si_post_burst_steady = 0;
                    }
                }
            }
        }
        if let (Some(aud), Some(ai)) = (obs.audio_nonzero_total, obs.ai_buffers_total) {
            if let Some((prev_now, prev_aud, prev_ai)) = h.last_audio_sample.replace((now, aud, ai)) {
                let dt = now.saturating_sub(prev_now);
                let aud_delta = aud.saturating_sub(prev_aud);
                let ai_delta = ai.saturating_sub(prev_ai);
                if aud_delta > 0 {
                    h.audio_active_fields = h.audio_active_fields.saturating_add(dt);
                    if let Some(watch) = h.audio_drop_watch {
                        if watch.silence_started || now > watch.start_field.saturating_add(r.audio_drop_grace) {
                            h.audio_drop_watch = None;
                        }
                    }
                } else if ai_delta > 0 {
                    h.audio_active_fields = 0;
                    if let Some(watch) = &mut h.audio_drop_watch {
                        let post_start = now.saturating_sub(prev_now.max(watch.start_field));
                        if !watch.silence_started {
                            if prev_now <= watch.start_field.saturating_add(r.audio_drop_grace) {
                                if post_start > 0 {
                                    watch.silence_started = true;
                                    watch.silent_fields = post_start;
                                }
                            } else {
                                h.audio_drop_watch = None;
                            }
                        } else {
                            watch.silent_fields = watch.silent_fields.saturating_add(post_start);
                        }
                    }
                } else {
                    h.audio_active_fields = 0;
                    h.audio_drop_watch = None;
                }
            } else if aud > 0 {
                h.audio_active_fields = now;
            }
        }
        h.blank = if obs.polled && obs.lit_hash.is_none() {
            h.blank + 1
        } else {
            0
        };
        let gap = h.unpolled;
        let blank = h.gap_blank;
        h.gap_blank = if obs.polled {
            0
        } else {
            blank + usize::from(obs.lit_hash.is_none())
        };
        h.unpolled = if obs.polled { 0 } else { gap + 1 };
        if h.deliveries < r.min_deliveries {
            return;
        }

        let reason = if now == r.prompt_at
            && !h.audible
            && h.cadence.is_some()
            && !h.cadence_changed
            && h.samples.iter().all(|s| s.lit.is_some())
            && (h.samples.iter().all(|s| s.changed) || h.samples.iter().all(|s| !s.changed))
            && h.samples.iter().filter(|s| s.polled).count() >= r.window / 2
        {
            Reason::Prompt
        } else if now < wander {
            return;
        } else if h.blank >= r.fade_fields && obs.polled {
            self.phase = Phase::Fading {
                until: now + r.fade_fields as u64,
            };
            return;
        } else if obs.polled && gap >= r.poll_gap && blank >= r.gap_blank {
            let previous = h.last_gap.replace(now);
            if !previous.is_some_and(|last| now - last <= r.gap_pair_within) {
                return;
            }
            // Let the guest finish loading before the next wander input.
            self.phase = Phase::Rest {
                until: now + r.settle_fields,
            };
            return;
        } else if h.early_start(now, obs.polled, r) {
            Reason::EarlyStart
        } else if h.paused(r) {
            Reason::Resume
        } else if h.audio_dropped(r) {
            h.audio_drop_watch = None;
            Reason::AudioResume
        } else if now.is_multiple_of(r.check_every) {
            let Some(reason) = h.menu(r).or_else(|| h.shoulder(r)) else {
                return;
            };
            reason
        } else {
            return;
        };
        if reason == Reason::Shoulder {
            let start = h.samples.len().saturating_sub(r.shoulder_loop_window);
            h.pre_tap = h.samples.range(start..).filter_map(|s| s.lit).collect();
        } else {
            h.pre_tap.clear();
        }
        self.phase = Phase::Taps {
            reason,
            next: now,
            index: 0,
        };
    }

    pub(super) fn action(&mut self, field: u64, tap_fields: u64) -> Action {
        let (reason, next, index) = match &mut self.phase {
            Phase::Watching | Phase::Done => return Action::Explore,
            Phase::Fading { .. } | Phase::Rest { .. } => return Action::Wait,
            Phase::Taps { reason, next, index } => (reason, next, index),
        };
        let r = &self.rules;
        if *reason == Reason::EarlyStart && field.saturating_add(tap_fields) >= r.early_start_cutoff {
            self.phase = Phase::Done;
            return Action::Explore;
        }
        if field < *next {
            return Action::Wait;
        }
        let taps = match reason {
            Reason::Prompt => std::slice::from_ref(&r.prompt_tap),
            Reason::MenuExit => &r.menu_taps[..],
            Reason::ConfirmSelection => &r.selection_taps[..],
            Reason::Shoulder => &r.shoulder_taps[..],
            Reason::EarlyStart | Reason::Resume | Reason::AudioResume | Reason::Skip => {
                std::slice::from_ref(&r.skip_tap)
            }
            _ => unreachable!("not a recovery tap"),
        };
        let action = Action::Tap(taps[*index].0, *reason);
        self.history.since_tap.clear();
        *index += 1;
        *next = field + r.tap_spacing;
        if *index == taps.len() {
            self.phase = Phase::Rest { until: *next };
        }
        action
    }
}

impl History {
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

    fn audio_dropped(&self, r: &Rules) -> bool {
        self.audio_drop_watch
            .is_some_and(|watch| watch.silence_started && watch.silent_fields >= r.audio_drop_silence)
    }

    fn paused(&self, r: &Rules) -> bool {
        let n = r.pause_window;
        let Some(start) = self.samples.len().checked_sub(n + r.pause_grace) else {
            return false;
        };
        if start < n || self.samples[start].delivered != Some(r.skip_tap.0) {
            return false;
        }
        let last = self.samples.back().unwrap().lit;
        last.is_some()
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
                >= r.pause_min_frames
    }

    fn menu(&self, r: &Rules) -> Option<Reason> {
        let s = &self.samples;
        if s.len() < r.window || s.iter().filter(|s| s.delivered.is_some()).count() < r.min_deliveries {
            return None;
        }
        let blank = s.iter().filter(|s| s.lit.is_none()).count();
        let frames = s.iter().filter_map(|s| s.lit).collect::<BTreeSet<_>>().len();
        if (2..=r.menu_max_frames).contains(&frames) && s.iter().all(|s| s.polled && s.lit.is_some()) {
            Some(Reason::MenuExit)
        } else if (2..=r.selection_max_frames).contains(&frames)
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

    fn shoulder(&self, r: &Rules) -> Option<Reason> {
        let s = &self.samples;
        let w = r.shoulder_loop_window;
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
