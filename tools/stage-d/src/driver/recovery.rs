use super::{button_mask, FieldObservation, Hold, PolicyError, Reason};
use serde::Deserialize;
use std::collections::{BTreeSet, VecDeque};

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
    tap_spacing: u64,
    cancel_frames: usize,
    pause_window: usize,
    pause_min_frames: usize,
    pause_grace: usize,
    skip_tap: Button,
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

#[derive(Default)]
struct History {
    samples: VecDeque<Sample>,
    last_delivered: Option<u64>,
    deliveries: usize,
    audible: bool,
    blank: usize,
    unpolled: usize,
    last_gap: Option<u64>,
    gap_blank: usize,
    last_si: Option<u64>,
    cadence: Option<u64>,
    cadence_changed: bool,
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
            Phase::Taps { next, index, .. } => {
                if index > 0 {
                    h.since_tap.extend(obs.lit_hash);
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
        if let Some(total) = obs.si_total {
            // A change in bus traffic after a read may be the guest acting on input.
            if let Some(last) = h.last_si.replace(total) {
                if h.deliveries > 0 {
                    let count = total.saturating_sub(last);
                    h.cadence_changed |= h.cadence.replace(count).is_some_and(|old| old != count);
                }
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
        } else if h.paused(r) {
            Reason::Resume
        } else if now.is_multiple_of(r.check_every) {
            let Some(reason) = h.menu(r) else { return };
            reason
        } else {
            return;
        };
        self.phase = Phase::Taps {
            reason,
            next: now,
            index: 0,
        };
    }

    pub(super) fn action(&mut self, field: u64) -> Action {
        let (reason, next, index) = match &mut self.phase {
            Phase::Watching | Phase::Done => return Action::Explore,
            Phase::Fading { .. } | Phase::Rest { .. } => return Action::Wait,
            Phase::Taps { reason, next, index } => (reason, next, index),
        };
        let r = &self.rules;
        if field < *next {
            return Action::Wait;
        }
        let taps = match reason {
            Reason::Prompt => std::slice::from_ref(&r.prompt_tap),
            Reason::MenuExit => &r.menu_taps[..],
            Reason::ConfirmSelection => &r.selection_taps[..],
            Reason::Resume | Reason::Skip => std::slice::from_ref(&r.skip_tap),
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
}
