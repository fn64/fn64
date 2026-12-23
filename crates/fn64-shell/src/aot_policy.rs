//! Which games to compile natively, in what order, and when to yield to play.
//!
//! Pure: no processes, files or clocks. [`crate::aot_manager`] describes the
//! library and the running builds, and carries out the [`Step`]s it is given.
//! A new cause for a build is a [`Reason`] and a rule in [`reason_to_build`].

/// How a game got on the player's shelf.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Played,
    /// The player dropped it, or its folder, on the window.
    Added,
    /// It was lying in a folder fn64 looks through.
    Found,
}

/// What the cache holds for a game, for the running engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Standing {
    Missing,
    /// Built, but by another engine revision.
    Stale,
    Current,
    /// This engine already tried and could not.
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// The player pressed a button for this game.
    Requested,
    Played,
    Added,
    EngineChanged,
}

impl Reason {
    pub fn is_automatic(self) -> bool {
        self != Self::Requested
    }
}

/// Why `source` deserves a native build nobody asked for, if it does.
pub fn reason_to_build(source: Source, standing: &Standing) -> Option<Reason> {
    match (standing, source) {
        (Standing::Current | Standing::Failed(_), _) => None,
        (Standing::Stale, _) => Some(Reason::EngineChanged),
        (Standing::Missing, Source::Played) => Some(Reason::Played),
        (Standing::Missing, Source::Added) => Some(Reason::Added),
        // A folder can hold hundreds of games the player never opens.
        (Standing::Missing, Source::Found) => None,
    }
}

/// What is being played on this profile, least demanding first.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Play {
    #[default]
    Nothing,
    Solo,
    /// A room's match: one late machine stalls everyone in it.
    Match,
}

/// What automatic builds do while a solo game runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BesideGame {
    /// Wait, stopping any that already run.
    #[default]
    Hold,
    /// Run one at a time under the system's background policy.
    Background,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rules {
    /// The player's setting for builds nobody asked for.
    pub automatic: bool,
    pub beside_game: BesideGame,
    /// Builds at once when nothing is being played.
    pub workers: usize,
}

/// Whether builds nobody asked for could run while `play` is on.
pub fn automatic_may_run(rules: Rules, play: Play) -> bool {
    rules.automatic
        && match play {
            Play::Nothing => true,
            Play::Solo => rules.beside_game == BesideGame::Background,
            Play::Match => false,
        }
}

/// How much of the machine a build may take. Fixed when it starts: a process
/// tree cannot be demoted afterwards without missing some of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pace {
    Full,
    Background,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job<K> {
    pub key: K,
    pub reason: Reason,
    /// Earlier first, among requests and among automatic builds separately.
    pub order: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Build<K> {
    pub job: Job<K>,
    pub pace: Pace,
    pub paused: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step<K> {
    Start(K, Pace),
    Pause(K),
    Resume(K),
    /// Forget a waiting job, or kill its build.
    Cancel(K),
}

/// The changes that bring `waiting` and `running` in line with the rules.
/// Applying them and asking again yields nothing.
pub fn decide<K: Clone>(
    rules: Rules,
    play: Play,
    waiting: &[Job<K>],
    running: &[Build<K>],
) -> Vec<Step<K>> {
    enum Item<'a, K> {
        Waiting(&'a Job<K>),
        Running(&'a Build<K>),
    }
    let mut items: Vec<(&Job<K>, Item<'_, K>)> = running
        .iter()
        .map(|build| (&build.job, Item::Running(build)))
        .chain(waiting.iter().map(|job| (job, Item::Waiting(job))))
        .collect();
    // Requests first. Then a build under way keeps its place, so a new
    // arrival never displaces one that is nearly done.
    items.sort_by_key(|(job, item)| {
        (
            job.reason.is_automatic(),
            matches!(item, Item::Waiting(_)),
            job.order,
        )
    });
    let (mut free, pace) = match play {
        Play::Nothing => (rules.workers, Pace::Full),
        Play::Solo => (1, Pace::Background),
        Play::Match => (0, Pace::Background),
    };
    let mut steps = Vec::new();
    for (job, item) in items {
        let automatic = job.reason.is_automatic();
        if automatic && !rules.automatic {
            steps.push(Step::Cancel(job.key.clone()));
            continue;
        }
        let held = automatic && !automatic_may_run(rules, play);
        let too_fast = play != Play::Nothing
            && matches!(&item, Item::Running(build) if build.pace == Pace::Full);
        let runs = free > 0 && !held && !too_fast;
        free -= usize::from(runs);
        match item {
            Item::Waiting(_) if runs => steps.push(Step::Start(job.key.clone(), pace)),
            Item::Running(build) if runs && build.paused => {
                steps.push(Step::Resume(job.key.clone()));
            }
            Item::Running(build) if !runs && !build.paused => {
                steps.push(Step::Pause(job.key.clone()));
            }
            _ => {}
        }
    }
    steps
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::slice::from_ref;

    const RULES: Rules = Rules {
        automatic: true,
        beside_game: BesideGame::Hold,
        workers: 2,
    };
    const BESIDE: Rules = Rules {
        beside_game: BesideGame::Background,
        ..RULES
    };

    fn job(key: &'static str, reason: Reason, order: u64) -> Job<&'static str> {
        Job { key, reason, order }
    }

    fn build(job: Job<&'static str>, pace: Pace) -> Build<&'static str> {
        Build {
            job,
            pace,
            paused: false,
        }
    }

    #[test]
    fn a_game_is_built_when_played_added_or_left_behind_by_an_update() {
        use Source::{Added, Found, Played};
        let failed = Standing::Failed("no".into());
        for (source, standing, reason) in [
            (Played, Standing::Missing, Some(Reason::Played)),
            (Added, Standing::Missing, Some(Reason::Added)),
            (Found, Standing::Missing, None),
            (Played, Standing::Stale, Some(Reason::EngineChanged)),
            (Found, Standing::Stale, Some(Reason::EngineChanged)),
            (Played, Standing::Current, None),
            (Played, failed, None),
        ] {
            assert_eq!(
                reason_to_build(source, &standing),
                reason,
                "{source:?} {standing:?}"
            );
        }
    }

    #[test]
    fn requests_go_first_then_the_most_recently_played() {
        let waiting = [
            job("older", Reason::EngineChanged, 1),
            job("recent", Reason::Played, 0),
            job("asked second", Reason::Requested, 9),
            job("asked first", Reason::Requested, 8),
        ];
        let start = |key| Step::Start(key, Pace::Full);
        assert_eq!(
            decide(RULES, Play::Nothing, &waiting, &[]),
            [start("asked first"), start("asked second")]
        );
        assert_eq!(
            decide(RULES, Play::Nothing, &waiting[..2], &[]),
            [start("recent"), start("older")]
        );
    }

    #[test]
    fn a_request_borrows_the_slot_of_an_automatic_build() {
        let old = build(job("old", Reason::Played, 0), Pace::Full);
        let new = build(job("new", Reason::Played, 1), Pace::Full);
        let asked = job("asked", Reason::Requested, 0);
        assert_eq!(
            decide(
                RULES,
                Play::Nothing,
                from_ref(&asked),
                &[old.clone(), new.clone()]
            ),
            [Step::Start("asked", Pace::Full), Step::Pause("new")]
        );
        let paused = Build {
            paused: true,
            ..new
        };
        assert_eq!(
            decide(RULES, Play::Nothing, &[], &[old.clone(), paused.clone()]),
            [Step::Resume("new")],
            "and gives it back"
        );
        let arrival = job("arrival", Reason::Played, 0);
        assert_eq!(
            decide(RULES, Play::Nothing, &[arrival], &[old, paused]),
            [Step::Resume("new")],
            "started work is finished before new work"
        );
    }

    #[test]
    fn held_automatic_builds_stop_and_wait_while_a_game_runs() {
        let running = build(job("running", Reason::Played, 0), Pace::Full);
        let waiting = job("waiting", Reason::Added, 1);
        assert_eq!(
            decide(RULES, Play::Solo, from_ref(&waiting), from_ref(&running)),
            [Step::Pause("running")]
        );
        let background = build(running.job.clone(), Pace::Background);
        assert_eq!(
            decide(RULES, Play::Solo, from_ref(&waiting), &[background]),
            [Step::Pause("running")],
            "a slow build is held too"
        );
        let paused = Build {
            paused: true,
            ..running
        };
        assert_eq!(
            decide(RULES, Play::Nothing, &[waiting], &[paused]),
            [Step::Resume("running"), Step::Start("waiting", Pace::Full)]
        );
    }

    #[test]
    fn allowed_automatic_builds_run_one_at_a_time_in_the_background() {
        let full = build(job("full", Reason::Played, 2), Pace::Full);
        let waiting = [
            job("current game", Reason::Played, 0),
            job("other", Reason::Added, 1),
        ];
        assert_eq!(
            decide(BESIDE, Play::Solo, &waiting, &[full]),
            [
                Step::Pause("full"),
                Step::Start("current game", Pace::Background)
            ],
            "a build started at full pace cannot be slowed, so it stops"
        );
        let running = build(waiting[0].clone(), Pace::Background);
        assert_eq!(decide(BESIDE, Play::Solo, &waiting[1..], &[running]), []);
    }

    #[test]
    fn a_request_made_in_a_game_runs_whatever_automatic_builds_do() {
        let asked = job("asked", Reason::Requested, 0);
        for rules in [
            RULES,
            BESIDE,
            Rules {
                automatic: false,
                ..RULES
            },
        ] {
            assert_eq!(
                decide(rules, Play::Solo, from_ref(&asked), &[]),
                [Step::Start("asked", Pace::Background)]
            );
        }
    }

    #[test]
    fn nothing_runs_during_a_match() {
        for rules in [RULES, BESIDE] {
            let running = [
                build(job("a", Reason::Requested, 0), Pace::Background),
                build(job("b", Reason::Played, 0), Pace::Background),
            ];
            let waiting = [job("c", Reason::Requested, 1)];
            assert_eq!(
                decide(rules, Play::Match, &waiting, &running),
                [Step::Pause("a"), Step::Pause("b")]
            );
        }
    }

    #[test]
    fn turning_automatic_builds_off_cancels_them_all_and_spares_requests() {
        let off = Rules {
            automatic: false,
            ..BESIDE
        };
        for play in [Play::Nothing, Play::Solo, Play::Match] {
            let asked = Build {
                paused: play == Play::Match,
                ..build(job("asked", Reason::Requested, 0), Pace::Background)
            };
            let running = [
                asked,
                build(job("running", Reason::Played, 0), Pace::Background),
                Build {
                    paused: true,
                    ..build(job("paused", Reason::Played, 1), Pace::Full)
                },
            ];
            let waiting = [job("waiting", Reason::EngineChanged, 2)];
            assert_eq!(
                decide(off, play, &waiting, &running),
                ["running", "paused", "waiting"].map(Step::Cancel),
                "{play:?}"
            );
        }
    }

    /// Every small situation, so no combination makes the manager flap.
    #[test]
    fn a_decision_once_carried_out_needs_nothing_more() {
        let reasons = [Reason::Requested, Reason::Played];
        for case in 0..(1u32 << 11) {
            let bit = |at: u32| case >> at & 1 == 1;
            let rules = Rules {
                automatic: bit(0),
                beside_game: [BesideGame::Hold, BesideGame::Background][usize::from(bit(1))],
                workers: 2,
            };
            let mut waiting: Vec<_> = (0..3u8)
                .map(|n| Job {
                    key: n,
                    reason: reasons[usize::from(bit(2 + u32::from(n)))],
                    order: u64::from(n),
                })
                .collect();
            let mut running: Vec<_> = (0..2u8)
                .map(|n| Build {
                    job: Job {
                        key: 10 + n,
                        reason: reasons[usize::from(bit(5 + 3 * u32::from(n)))],
                        order: u64::from(n),
                    },
                    pace: [Pace::Full, Pace::Background][usize::from(bit(6 + 3 * u32::from(n)))],
                    paused: bit(7 + 3 * u32::from(n)),
                })
                .collect();
            for play in [Play::Nothing, Play::Solo, Play::Match] {
                for step in decide(rules, play, &waiting, &running) {
                    match step {
                        Step::Start(key, pace) => {
                            let at = waiting.iter().position(|job| job.key == key).unwrap();
                            running.push(Build {
                                job: waiting.remove(at),
                                pace,
                                paused: false,
                            });
                        }
                        Step::Pause(key) | Step::Resume(key) => {
                            let build = running.iter_mut().find(|build| build.job.key == key);
                            let build = build.unwrap();
                            build.paused = !build.paused;
                        }
                        Step::Cancel(key) => {
                            waiting.retain(|job| job.key != key);
                            running.retain(|build| build.job.key != key);
                        }
                    }
                }
                assert_eq!(
                    decide(rules, play, &waiting, &running),
                    [],
                    "{case:#b} {play:?}"
                );
                let active = running.iter().filter(|build| !build.paused).count();
                assert!(active <= [2, 1, 0][play as usize], "{case:#b} {play:?}");
            }
        }
    }
}
