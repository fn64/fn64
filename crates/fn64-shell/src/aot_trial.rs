//! Whether a native game that was just built may be offered to the player.
//!
//! The game plays its first fields in a process of its own, without a window,
//! sound or the player's files ([`crate::aot_manager`] starts it,
//! `game::trial` is that process). Pure: what it said, how it ended and what
//! that means.

use serde::{Deserialize, Serialize};

/// Maximum fields a trial plays, ten seconds of a 60 Hz game. In 57 games with
/// a record of their first 600 fields, the first picture that is not one flat
/// colour came by field 178 (median 32), so this ceiling gives slow-booting
/// intros ample patience while healthy native builds pass early once they stay
/// up cleanly for [`EARLY_PASS_STREAK`] additional fields across at least 3
/// reports after first producing non-flat output and executing compiled code.
pub const FIELDS: u32 = 600;
/// Additional fields a trial must stay up cleanly across at least
/// `EARLY_PASS_STREAK / REPORT_EVERY` (`>= 3`) monotonic progress reports
/// after first observing both non-flat output (`!flat`) and compiled native
/// execution (`compiled > 0`) before exiting early with [`Outcome::Reached`].
///
/// Since `flat` is sticky-false and `compiled` is monotonic once observed,
/// this window verifies the build stays alive without crashing or stalling
/// after its first native picture. Slow-booting, flat-only, and non-native
/// builds still run up to the full [`FIELDS`] ceiling.
pub const EARLY_PASS_STREAK: u32 = 30;
/// How often a trial says how far it is.
pub const REPORT_EVERY: u32 = 10;
/// How often an undecided trial is tried again, each time by a later process.
pub const ATTEMPTS: u32 = 3;

const SCHEMA: &str = "fn64.trial-start.v1";

/// One line of a trial's stdout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub fields: u32,
    /// Every picture so far was one flat colour, or there was none.
    pub flat: bool,
    /// How often the game entered code compiled for it.
    pub compiled: u64,
}

#[derive(Serialize, Deserialize)]
struct Line {
    schema: String,
    fields: u32,
    flat: bool,
    compiled: u64,
}

impl Progress {
    pub fn line(self) -> String {
        let line = Line {
            schema: SCHEMA.to_owned(),
            fields: self.fields,
            flat: self.flat,
            compiled: self.compiled,
        };
        serde_json::to_string(&line).expect("a struct of plain values")
    }

    /// `None` for anything else the game prints.
    pub fn parse(line: &str) -> Option<Self> {
        let line: Line = serde_json::from_str(line).ok()?;
        (line.schema == SCHEMA).then_some(Self {
            fields: line.fields,
            flat: line.flat,
            compiled: line.compiled,
        })
    }
}

/// How one engine's trial ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// It played all [`FIELDS`], or sustained [`EARLY_PASS_STREAK`] healthy
    /// non-flat native fields, and exited cleanly. `native` is whether any
    /// compiled code ran: a build for another ROM plays on the dynamic engine.
    Reached {
        fields: u32,
        flat: bool,
        native: bool,
    },
    /// It ended by itself before that, or badly after it.
    Crashed { fields: u32 },
    /// It was silent for too long: the game hangs, or the computer is slow.
    Stalled { fields: u32 },
    /// Somebody else ended it.
    Killed,
}

/// How the process of a trial ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    Success,
    Failure,
    /// By a signal other processes send, such as SIGKILL when memory runs out.
    Killed,
    /// By fn64, because it was silent for too long.
    Stalled,
}

/// Tracks a trial's progress reports to decide both early-pass exit (inside
/// `--trial-start`) and the final [`Outcome`] (in [`crate::aot_manager`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TrialObserver {
    last: Option<Progress>,
    first_healthy_field: Option<u32>,
    healthy_reports: u32,
}

impl TrialObserver {
    /// Minimum distinct healthy progress reports required after the first
    /// healthy report so a single jump in field count cannot forge a streak.
    const MIN_STREAK_REPORTS: u32 = EARLY_PASS_STREAK / REPORT_EVERY;

    /// Record one progress report and return `true` once the build has
    /// sustained non-flat native execution across [`EARLY_PASS_STREAK`]
    /// fields.
    pub fn observe(&mut self, progress: Progress) -> bool {
        let monotonic = self
            .last
            .is_none_or(|prev| progress.fields > prev.fields);
        self.last = Some(progress);
        if !progress.flat && progress.compiled > 0 {
            if !monotonic {
                self.first_healthy_field = Some(progress.fields);
                self.healthy_reports = 0;
                return false;
            }
            match self.first_healthy_field {
                None => {
                    self.first_healthy_field = Some(progress.fields);
                    self.healthy_reports = 0;
                    false
                }
                Some(since) => {
                    self.healthy_reports = self.healthy_reports.saturating_add(1);
                    progress.fields.saturating_sub(since) >= EARLY_PASS_STREAK
                        && self.healthy_reports >= Self::MIN_STREAK_REPORTS
                }
            }
        } else {
            self.first_healthy_field = None;
            self.healthy_reports = 0;
            false
        }
    }

    /// Whether observed progress has satisfied the early-pass stability streak.
    pub fn early_passed(&self) -> bool {
        matches!(
            (self.last, self.first_healthy_field),
            (Some(last), Some(since))
                if !last.flat
                    && last.compiled > 0
                    && last.fields.saturating_sub(since) >= EARLY_PASS_STREAK
                    && self.healthy_reports >= Self::MIN_STREAK_REPORTS
        )
    }

    pub fn finish(self, end: End) -> Outcome {
        let fields = self.last.map_or(0, |last| last.fields);
        match (end, self.last) {
            (End::Success, Some(last)) if fields >= FIELDS || self.early_passed() => {
                Outcome::Reached {
                    fields: last.fields,
                    flat: last.flat,
                    native: last.compiled > 0,
                }
            }
            (End::Success | End::Failure, _) => Outcome::Crashed { fields },
            (End::Killed, _) => Outcome::Killed,
            (End::Stalled, _) => Outcome::Stalled { fields },
        }
    }
}

impl Outcome {
    pub fn new(last: Option<Progress>, end: End) -> Self {
        let mut observer = TrialObserver::default();
        if let Some(progress) = last {
            observer.observe(progress);
        }
        observer.finish(end)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Passed {
        fields: u32,
        flat: bool,
    },
    Refused(String),
    /// Not a pass. The game stays dynamic and is tried again.
    Undecided(String),
}

/// What the native game's trial means. `dynamic` plays the same fields on the
/// dynamic engine, and is only asked where that can tell a broken build from a
/// game that starts slowly or a computer that cannot run either.
pub fn judge<E>(
    native: Outcome,
    dynamic: impl FnOnce() -> Result<Outcome, E>,
) -> Result<Verdict, E> {
    use Outcome::{Crashed, Killed, Reached, Stalled};
    let undecided = |why: &str| Ok(Verdict::Undecided(why.to_owned()));
    match native {
        Reached { native: false, .. } => Ok(Verdict::Refused(
            "it played without any of its compiled code".to_owned(),
        )),
        Reached {
            fields,
            flat: false,
            ..
        } => Ok(Verdict::Passed {
            fields,
            flat: false,
        }),
        Reached {
            fields,
            flat: true,
            ..
        } => match dynamic()? {
            Reached {
                flat: true,
                native: false,
                ..
            } => Ok(Verdict::Passed { fields, flat: true }),
            Reached {
                flat: false,
                native: false,
                ..
            } => undecided("it shows no picture where compatibility fallback does"),
            _ => undecided("it shows no picture, and compatibility fallback could not be compared"),
        },
        Crashed { fields } => match dynamic()? {
            Reached { native: false, .. } => Ok(Verdict::Refused(format!(
                "it crashed after {fields} fields, and compatibility fallback did not"
            ))),
            _ => undecided("it crashed, and compatibility fallback did not get far enough either"),
        },
        Stalled { fields } => Ok(Verdict::Undecided(format!(
            "it did not go on after {fields} fields"
        ))),
        Killed => undecided("the system stopped it"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_read_as_it_was_written_and_nothing_else_is() {
        let progress = Progress {
            fields: 40,
            flat: true,
            compiled: 7,
        };
        assert_eq!(Progress::parse(&progress.line()), Some(progress));
        for other in [
            "[fn64-shell] booting thread 0",
            "",
            "{}",
            r#"{"schema":"fn64.trial-start.v2","fields":600,"flat":false,"compiled":7}"#,
            r#"{"schema":"fn64.trial-start.v1","fields":600,"compiled":7}"#,
            r#"{"schema":"fn64.trial-start.v1","fields":600,"flat":false}"#,
        ] {
            assert_eq!(Progress::parse(other), None, "{other}");
        }
    }

    #[test]
    fn only_a_whole_trial_that_ended_well_is_a_full_one() {
        let at = |fields, flat, compiled| {
            Some(Progress {
                fields,
                flat,
                compiled,
            })
        };
        let reached = |fields, flat, native| Outcome::Reached {
            fields,
            flat,
            native,
        };
        for (last, end, outcome) in [
            (at(600, false, 1), End::Success, reached(600, false, true)),
            (at(600, true, 1), End::Success, reached(600, true, true)),
            (at(600, false, 0), End::Success, reached(600, false, false)),
            (
                at(590, false, 1),
                End::Success,
                Outcome::Crashed { fields: 590 },
            ),
            (
                at(600, false, 1),
                End::Failure,
                Outcome::Crashed { fields: 600 },
            ),
            (None, End::Success, Outcome::Crashed { fields: 0 }),
            (None, End::Failure, Outcome::Crashed { fields: 0 }),
            (at(600, false, 1), End::Killed, Outcome::Killed),
            (
                at(30, false, 1),
                End::Stalled,
                Outcome::Stalled { fields: 30 },
            ),
        ] {
            assert_eq!(Outcome::new(last, end), outcome, "{last:?} {end:?}");
        }
    }

    #[test]
    fn healthy_native_stream_passes_early_after_stability_streak() {
        let mut observer = TrialObserver::default();
        for (fields, expected_ready) in [(10, false), (20, false), (30, false), (40, true)] {
            assert_eq!(
                observer.observe(Progress {
                    fields,
                    flat: false,
                    compiled: 1_000,
                }),
                expected_ready,
                "field {fields}"
            );
        }
        assert!(observer.early_passed());
        assert_eq!(
            observer.finish(End::Success),
            Outcome::Reached {
                fields: 40,
                flat: false,
                native: true,
            }
        );
        // A crash right after reaching the streak still fails as a crash.
        assert_eq!(
            observer.finish(End::Failure),
            Outcome::Crashed { fields: 40 }
        );
    }

    #[test]
    fn slow_booting_rom_waits_for_first_picture_then_passes_early() {
        let mut observer = TrialObserver::default();
        for fields in (REPORT_EVERY..=190).step_by(REPORT_EVERY as usize) {
            assert!(!observer.observe(Progress {
                fields,
                flat: true,
                compiled: 500,
            }));
        }
        for (fields, expected_ready) in [(200, false), (210, false), (220, false), (230, true)] {
            assert_eq!(
                observer.observe(Progress {
                    fields,
                    flat: false,
                    compiled: 500,
                }),
                expected_ready,
                "field {fields}"
            );
        }
        assert_eq!(
            observer.finish(End::Success),
            Outcome::Reached {
                fields: 230,
                flat: false,
                native: true,
            }
        );
    }

    #[test]
    fn non_native_flat_only_and_premature_exit_never_early_pass() {
        // Non-native (compiled == 0) must run to FIELDS and be refused.
        let mut non_native = TrialObserver::default();
        for fields in (REPORT_EVERY..=100).step_by(REPORT_EVERY as usize) {
            assert!(!non_native.observe(Progress {
                fields,
                flat: false,
                compiled: 0,
            }));
        }
        assert!(!non_native.early_passed());
        assert_eq!(
            non_native.finish(End::Success),
            Outcome::Crashed { fields: 100 }
        );

        // Flat-only native must run to FIELDS.
        let mut flat_only = TrialObserver::default();
        for fields in (REPORT_EVERY..=300).step_by(REPORT_EVERY as usize) {
            assert!(!flat_only.observe(Progress {
                fields,
                flat: true,
                compiled: 42,
            }));
        }
        assert!(!flat_only.early_passed());
        assert_eq!(
            flat_only.finish(End::Success),
            Outcome::Crashed { fields: 300 }
        );

        // Premature exit before EARLY_PASS_STREAK completes is a crash.
        let mut premature = TrialObserver::default();
        assert!(!premature.observe(Progress {
            fields: 10,
            flat: false,
            compiled: 10,
        }));
        assert!(!premature.observe(Progress {
            fields: 20,
            flat: false,
            compiled: 20,
        }));
        assert!(!premature.early_passed());
        assert_eq!(
            premature.finish(End::Success),
            Outcome::Crashed { fields: 20 }
        );

        // A single jump from field 10 straight to field 50 without intermediate
        // reports cannot satisfy the streak report count.
        let mut jumped = TrialObserver::default();
        assert!(!jumped.observe(Progress {
            fields: 10,
            flat: false,
            compiled: 10,
        }));
        assert!(!jumped.observe(Progress {
            fields: 50,
            flat: false,
            compiled: 10,
        }));
        assert!(!jumped.early_passed());
        assert_eq!(
            jumped.finish(End::Success),
            Outcome::Crashed { fields: 50 }
        );
    }

    #[test]
    fn a_build_passes_or_fails_only_on_evidence() {
        use Outcome::{Crashed, Killed, Reached, Stalled};
        const fn reached(flat: bool, native: bool) -> Outcome {
            Reached {
                fields: FIELDS,
                flat,
                native,
            }
        }
        const NATIVE: Outcome = reached(false, true);
        const NATIVE_EARLY: Outcome = Reached {
            fields: 40,
            flat: false,
            native: true,
        };
        const NATIVE_FLAT: Outcome = reached(true, true);
        const PICTURE: Outcome = reached(false, false);
        const FLAT: Outcome = reached(true, false);
        const CRASH: Outcome = Crashed { fields: 0 };
        const HANG: Outcome = Stalled { fields: 0 };
        for (native, dynamic, expected) in [
            // `None`: the dynamic engine is not asked.
            (NATIVE, None, "passed"),
            (NATIVE_EARLY, None, "passed early"),
            (PICTURE, None, "refused"),
            (FLAT, None, "refused"),
            (HANG, None, "undecided"),
            (Killed, None, "undecided"),
            (NATIVE_FLAT, Some(FLAT), "passed flat"),
            (NATIVE_FLAT, Some(PICTURE), "undecided"),
            (NATIVE_FLAT, Some(CRASH), "undecided"),
            (NATIVE_FLAT, Some(HANG), "undecided"),
            (NATIVE_FLAT, Some(Killed), "undecided"),
            // A comparison that ran the native code as well is none.
            (NATIVE_FLAT, Some(NATIVE_FLAT), "undecided"),
            (CRASH, Some(NATIVE), "undecided"),
            (CRASH, Some(PICTURE), "refused"),
            (CRASH, Some(FLAT), "refused"),
            (CRASH, Some(CRASH), "undecided"),
            (CRASH, Some(HANG), "undecided"),
            (CRASH, Some(Killed), "undecided"),
        ] {
            let mut asked = false;
            let verdict = judge(native, || {
                asked = true;
                Ok::<_, ()>(dynamic.unwrap_or(Killed))
            });
            let verdict = match verdict.unwrap() {
                Verdict::Passed {
                    fields: 40,
                    flat: false,
                } => "passed early",
                Verdict::Passed { flat: false, .. } => "passed",
                Verdict::Passed { flat: true, .. } => "passed flat",
                Verdict::Refused(_) => "refused",
                Verdict::Undecided(_) => "undecided",
            };
            assert_eq!(verdict, expected, "{native:?} {dynamic:?}");
            assert_eq!(asked, dynamic.is_some(), "{native:?} {dynamic:?}");
        }
        assert_eq!(
            judge(NATIVE_FLAT, || Err("interrupted")),
            Err("interrupted")
        );
    }
}
