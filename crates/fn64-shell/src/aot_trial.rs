//! Whether a native game that was just built may be offered to the player.
//!
//! The game plays its first fields in a process of its own, without a window,
//! sound or the player's files ([`crate::aot_manager`] starts it,
//! `game::trial` is that process). Pure: what it said, how it ended and what
//! that means.

use serde::{Deserialize, Serialize};

/// How far a trial plays, ten seconds of a 60 Hz game. In 57 games with a
/// record of their first 600 fields, the first picture that is not one flat
/// colour came by field 178 (median 32), so this is three times the slowest,
/// and what lies behind the picture, such as the first scene change, is played
/// as well.
pub const FIELDS: u32 = 600;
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
    /// It played all [`FIELDS`] and exited. `native` is whether any compiled
    /// code ran: a build for another ROM plays on the dynamic engine.
    Reached { flat: bool, native: bool },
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

impl Outcome {
    pub fn new(last: Option<Progress>, end: End) -> Self {
        let fields = last.map_or(0, |last| last.fields);
        match (end, last) {
            (End::Success, Some(last)) if fields >= FIELDS => Self::Reached {
                flat: last.flat,
                native: last.compiled > 0,
            },
            (End::Success | End::Failure, _) => Self::Crashed { fields },
            (End::Killed, _) => Self::Killed,
            (End::Stalled, _) => Self::Stalled { fields },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Passed {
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
        Reached { flat: false, .. } => Ok(Verdict::Passed { flat: false }),
        Reached { flat: true, .. } => match dynamic()? {
            Reached {
                flat: true,
                native: false,
            } => Ok(Verdict::Passed { flat: true }),
            Reached {
                flat: false,
                native: false,
            } => undecided("it shows no picture where Instant Play does"),
            _ => undecided("it shows no picture, and Instant Play could not be compared"),
        },
        Crashed { fields } => match dynamic()? {
            Reached { native: false, .. } => Ok(Verdict::Refused(format!(
                "it crashed after {fields} fields, and Instant Play did not"
            ))),
            _ => undecided("it crashed, and Instant Play did not get far enough either"),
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
        let reached = |flat, native| Outcome::Reached { flat, native };
        for (last, end, outcome) in [
            (at(600, false, 1), End::Success, reached(false, true)),
            (at(600, true, 1), End::Success, reached(true, true)),
            (at(600, false, 0), End::Success, reached(false, false)),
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
    fn a_build_passes_or_fails_only_on_evidence() {
        use Outcome::{Crashed, Killed, Reached, Stalled};
        const fn reached(flat: bool, native: bool) -> Outcome {
            Reached { flat, native }
        }
        const NATIVE: Outcome = reached(false, true);
        const NATIVE_FLAT: Outcome = reached(true, true);
        const PICTURE: Outcome = reached(false, false);
        const FLAT: Outcome = reached(true, false);
        const CRASH: Outcome = Crashed { fields: 0 };
        const HANG: Outcome = Stalled { fields: 0 };
        for (native, dynamic, expected) in [
            // `None`: the dynamic engine is not asked.
            (NATIVE, None, "passed"),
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
                Verdict::Passed { flat: false } => "passed",
                Verdict::Passed { flat: true } => "passed flat",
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
