//! Which games to compile natively, in what order, and when to yield to play.
//!
//! Pure: no processes, files or clocks. [`crate::aot_manager`] describes the
//! library and the running builds, and carries out the [`Step`]s it is given.
//! Each finished build is tried before it is offered; a trial is a [`Job`] too.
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
    /// Built and never tried, so not offered: see [`crate::aot_trial`].
    Untried,
    Current,
    /// Working native build is active, and a newer observed execution plan is
    /// ready to compile in the background without retiring the active build.
    RefreshObserved,
    /// Working native build is active, and a compiled observed-plan upgrade
    /// sits staged in `refresh/` awaiting its out-of-sight trial before swap.
    RefreshUntried,
    /// As good as [`Self::Current`], but the player went back to Instant Play.
    Declined,
    /// This engine already tried and could not.
    Failed(String),
}

/// What a game needs next on its way to native code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Work {
    Build,
    /// Play the first fields of a finished build out of sight.
    Trial,
}

impl Work {
    /// What `standing` leaves to do. A failure is final unless asked for.
    pub fn after(standing: &Standing) -> Option<Self> {
        match standing {
            Standing::Missing | Standing::Stale | Standing::RefreshObserved => Some(Self::Build),
            Standing::Untried | Standing::RefreshUntried => Some(Self::Trial),
            Standing::Current | Standing::Declined | Standing::Failed(_) => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// The player pressed a button for this game.
    Requested,
    /// They did so before fn64 last ended. It goes on where it was, and is not
    /// another chance for a build that failed since.
    Resumed,
    /// They started this game and wait for it, so it is built alone.
    /// `again` is another chance for a build that failed.
    Launch {
        again: bool,
    },
    Played,
    Added,
    EngineChanged,
    /// A newer observed execution plan is ready to upgrade an active native build.
    ObservedUpdated,
    /// There is a build that nobody has tried yet.
    Built,
}

impl Reason {
    pub fn is_automatic(self) -> bool {
        !matches!(self, Self::Requested | Self::Resumed | Self::Launch { .. })
    }

    /// Whether the player gives a build that failed another chance.
    pub fn asks_again(self) -> bool {
        matches!(self, Self::Requested | Self::Launch { again: true })
    }

    /// Why a job that is there for `self` is done once `later` asks for it too.
    pub fn joined_by(self, later: Self) -> Self {
        match (self, later) {
            (Self::Launch { again }, other) | (other, Self::Launch { again }) => Self::Launch {
                again: again || other.asks_again(),
            },
            (earlier, later) if earlier.is_automatic() => later,
            (_, Self::Requested) => Self::Requested,
            (earlier, _) => earlier,
        }
    }

    pub(crate) fn rank(self) -> u8 {
        match self {
            Self::Launch { .. } => 0,
            Self::Requested | Self::Resumed => 1,
            Self::Played | Self::Added | Self::EngineChanged | Self::Built => 2,
            Self::ObservedUpdated => 3,
        }
    }
}

/// Why `source` deserves work on a native build nobody asked for, if it does.
pub fn reason_to_build(source: Source, standing: &Standing) -> Option<Reason> {
    match (standing, source) {
        (Standing::Current | Standing::Declined | Standing::Failed(_), _) => None,
        (Standing::Untried, _) => Some(Reason::Built),
        (Standing::Stale, _) => Some(Reason::EngineChanged),
        (Standing::RefreshObserved | Standing::RefreshUntried, _) => Some(Reason::ObservedUpdated),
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
    /// Wait, putting back any that already run.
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

/// Default total shard compile job budget for a host with `cores` logical
/// CPUs, matching `fn64-discover`'s `default_shard_compile_jobs`: use all
/// available cores up to 8, and reserve 2 cores above 8 so high-core hosts
/// stay responsive.
pub fn default_shard_compile_jobs(cores: usize) -> usize {
    if cores <= 8 {
        cores.max(1)
    } else {
        cores.saturating_sub(2).max(8)
    }
}

/// Cap compiler job concurrency (`FN64_RECOMPILE_JOBS`) for one build.
///
/// During active gameplay ([`Pace::Background`]), cap compiler parallelism at
/// `min(2, max(1, cores / 2))` so background builds never starve gameplay
/// audio or frame pacing. When idle ([`Pace::Full`]), foreground
/// [`Reason::Launch`] builds preempt to #1 and get full `cores`, while
/// background/batch builds split [`default_shard_compile_jobs`] across
/// `active_slots` (`max(1, total_jobs / active_slots)`, yielding `>= 2` on all
/// `>= 4`-core hosts while guaranteeing `active_slots * per_slot <= total_jobs`
/// on every `>= 2`-core host).
pub fn compiler_jobs(cores: usize, active_slots: usize, reason: Reason, pace: Pace) -> usize {
    let cores = cores.max(1);
    let total_jobs = default_shard_compile_jobs(cores);
    match pace {
        Pace::Background => (cores / 2).clamp(1, 2),
        Pace::Full => match reason {
            Reason::Launch { .. } => cores,
            _ => {
                let slots = active_slots.max(1);
                (total_jobs / slots).max(1)
            }
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job<K> {
    pub key: K,
    pub work: Work,
    pub reason: Reason,
    /// Earlier first, among requests and among automatic builds separately.
    pub order: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Build<K> {
    pub job: Job<K>,
    pub pace: Pace,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step<K> {
    Start(K, Pace),
    /// Kill its build and let it wait again. Finished shards are kept.
    PutBack(K),
    /// Forget a waiting job, or kill its build.
    Cancel(K),
}

/// The changes that bring `waiting` and `running` in line with the rules.
/// Applying them and asking again until nothing is left takes two rounds: a
/// build too fast for a game is put back before it starts again slowly.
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
    // The game the player waits for, then requests. Then a build under way
    // keeps its place, so a new arrival never displaces one that is nearly done.
    items.sort_by_key(|(job, item)| {
        (
            job.reason.rank(),
            matches!(item, Item::Waiting(_)),
            job.order,
        )
    });
    let mut jobs = items.iter().map(|(job, _)| job);
    let waited_for = jobs.any(|job| matches!(job.reason, Reason::Launch { .. }));
    let (mut free, pace) = match play {
        // The player looks at a clock until it is done, so nothing slows it.
        Play::Nothing if waited_for => (1, Pace::Full),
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
        // A trial never shares the machine with a game, whoever asked for it:
        // the player would notice, and it would run too slowly to tell much.
        let held = (automatic && !automatic_may_run(rules, play))
            || (job.work == Work::Trial && play != Play::Nothing);
        let too_fast = play != Play::Nothing
            && matches!(&item, Item::Running(build) if build.pace == Pace::Full);
        let runs = free > 0 && !held && !too_fast;
        free -= usize::from(runs);
        match item {
            Item::Waiting(_) if runs => steps.push(Step::Start(job.key.clone(), pace)),
            Item::Running(_) if !runs => steps.push(Step::PutBack(job.key.clone())),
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
        Job {
            key,
            work: Work::Build,
            reason,
            order,
        }
    }

    fn build(job: Job<&'static str>, pace: Pace) -> Build<&'static str> {
        Build { job, pace }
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
            (Played, Standing::Declined, None),
            (Played, failed, None),
            (Played, Standing::RefreshObserved, Some(Reason::ObservedUpdated)),
            (Found, Standing::RefreshObserved, Some(Reason::ObservedUpdated)),
            (Played, Standing::RefreshUntried, Some(Reason::ObservedUpdated)),
            (Found, Standing::RefreshUntried, Some(Reason::ObservedUpdated)),
            // Built before apps tried their builds, perhaps.
            (Found, Standing::Untried, Some(Reason::Built)),
        ] {
            assert_eq!(
                reason_to_build(source, &standing),
                reason,
                "{source:?} {standing:?}"
            );
        }
        assert_eq!(Work::after(&Standing::RefreshObserved), Some(Work::Build));
        assert_eq!(Work::after(&Standing::RefreshUntried), Some(Work::Trial));
    }

    #[test]
    fn observed_refreshes_yield_to_first_time_builds_and_respect_automatic_toggle() {
        let waiting = [
            job("refresh", Reason::ObservedUpdated, 0),
            job("first_build", Reason::Played, 5),
            job("stale_build", Reason::EngineChanged, 6),
        ];
        assert_eq!(
            decide(RULES, Play::Nothing, &waiting, &[]),
            [
                Step::Start("first_build", Pace::Full),
                Step::Start("stale_build", Pace::Full),
            ],
            "games without a working native build go ahead of observed refreshes"
        );
        let off = Rules {
            automatic: false,
            ..BESIDE
        };
        assert_eq!(
            decide(off, Play::Nothing, &waiting[..1], &[]),
            [Step::Cancel("refresh")],
            "automatic toggle cancels background observed refreshes"
        );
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
            [Step::Start("asked", Pace::Full), Step::PutBack("new")]
        );
        let arrival = job("arrival", Reason::Played, 0);
        assert_eq!(
            decide(RULES, Play::Nothing, &[arrival], &[old, new]),
            [],
            "started work is finished before new work"
        );
    }

    #[test]
    fn the_game_the_player_waits_for_is_built_alone() {
        let running = [
            build(job("one", Reason::Requested, 0), Pace::Full),
            build(job("two", Reason::Requested, 1), Pace::Full),
        ];
        let launch = job("launch", Reason::Launch { again: false }, 9);
        assert_eq!(
            decide(RULES, Play::Nothing, from_ref(&launch), &running),
            [
                Step::Start("launch", Pace::Full),
                Step::PutBack("one"),
                Step::PutBack("two")
            ],
            "it has the machine to itself"
        );
        let off = Rules {
            automatic: false,
            ..RULES
        };
        assert_eq!(
            decide(off, Play::Solo, from_ref(&launch), &[]),
            [Step::Start("launch", Pace::Background)],
            "the switch and another window's game do not hold it"
        );
    }

    #[test]
    fn a_job_that_is_asked_for_twice_keeps_the_stronger_reason() {
        use Reason::{Launch, Played, Requested, Resumed};
        let again = Launch { again: true };
        let once = Launch { again: false };
        for (earlier, later, joined) in [
            (Played, Resumed, Resumed),
            (Played, Requested, Requested),
            (Resumed, Requested, Requested),
            (Requested, Resumed, Requested),
            (Played, once, once),
            (Resumed, once, once),
            (Requested, once, again),
            (once, Requested, again),
            (once, Resumed, once),
            (again, once, again),
        ] {
            assert_eq!(earlier.joined_by(later), joined, "{earlier:?} {later:?}");
        }
    }

    #[test]
    fn held_automatic_builds_wait_while_a_game_runs() {
        let running = build(job("running", Reason::Played, 0), Pace::Full);
        let waiting = job("waiting", Reason::Added, 1);
        assert_eq!(
            decide(RULES, Play::Solo, from_ref(&waiting), from_ref(&running)),
            [Step::PutBack("running")]
        );
        let background = build(running.job.clone(), Pace::Background);
        assert_eq!(
            decide(RULES, Play::Solo, from_ref(&waiting), &[background]),
            [Step::PutBack("running")],
            "a slow build is held too"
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
                Step::PutBack("full"),
                Step::Start("current game", Pace::Background)
            ],
            "a build started at full pace cannot be slowed, so it starts over"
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
    fn a_trial_waits_for_every_game_to_end_even_if_it_was_asked_for() {
        for reason in [Reason::Requested, Reason::Resumed, Reason::Built] {
            let trial = Job {
                work: Work::Trial,
                ..job("trial", reason, 0)
            };
            let other = job("build", Reason::Requested, 1);
            for play in [Play::Solo, Play::Match] {
                for pace in [Pace::Full, Pace::Background] {
                    let running = build(trial.clone(), pace);
                    assert_eq!(
                        decide(BESIDE, play, &[], from_ref(&running)),
                        [Step::PutBack("trial")]
                    );
                }
                assert_eq!(decide(BESIDE, play, from_ref(&trial), &[]), []);
            }
            assert_eq!(
                decide(BESIDE, Play::Solo, &[trial.clone(), other], &[]),
                [Step::Start("build", Pace::Background)],
                "it does not take the one place either"
            );
            assert_eq!(
                decide(RULES, Play::Nothing, from_ref(&trial), &[]),
                [Step::Start("trial", Pace::Full)]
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
                [Step::PutBack("a"), Step::PutBack("b")]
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
            let running = [build(job("running", Reason::Played, 0), Pace::Background)];
            let waiting = [
                job("asked", Reason::Requested, 0),
                job("waiting", Reason::EngineChanged, 2),
            ];
            let steps = decide(off, play, &waiting, &running);
            let cancelled = steps
                .iter()
                .filter(|step| !matches!(step, Step::Start("asked", _)));
            assert!(
                cancelled.eq(&["running", "waiting"].map(Step::Cancel)),
                "{play:?}"
            );
        }
    }

    /// Every small situation, so no combination makes the manager flap.
    #[test]
    fn decisions_settle_within_two_rounds() {
        let reasons = [Reason::Requested, Reason::Played];
        let work = [Work::Build, Work::Trial];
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
                    work: work[usize::from(n == 0 && bit(9))],
                    reason: reasons[usize::from(bit(2 + u32::from(n)))],
                    order: u64::from(n),
                })
                .collect();
            let mut running: Vec<_> = (0..2u8)
                .map(|n| Build {
                    job: Job {
                        key: 10 + n,
                        work: work[usize::from(n == 0 && bit(10))],
                        reason: reasons[usize::from(bit(5 + 2 * u32::from(n)))],
                        order: u64::from(n),
                    },
                    pace: [Pace::Full, Pace::Background][usize::from(bit(6 + 2 * u32::from(n)))],
                })
                .collect();
            for play in [Play::Nothing, Play::Solo, Play::Match] {
                for _ in 0..2 {
                    for step in decide(rules, play, &waiting, &running) {
                        let at = |key| running.iter().position(|build| build.job.key == key);
                        match step {
                            Step::Start(key, pace) => {
                                let at = waiting.iter().position(|job| job.key == key).unwrap();
                                let job = waiting.remove(at);
                                running.push(Build { job, pace });
                            }
                            Step::PutBack(key) => {
                                let at = at(key).unwrap();
                                waiting.push(running.remove(at).job);
                            }
                            Step::Cancel(key) => {
                                waiting.retain(|job| job.key != key);
                                running.retain(|build| build.job.key != key);
                            }
                        }
                    }
                }
                assert_eq!(
                    decide(rules, play, &waiting, &running),
                    [],
                    "{case:#b} {play:?}"
                );
                let most = [2, 1, 0][play as usize];
                assert!(running.len() <= most, "{case:#b} {play:?}");
            }
        }
    }

    #[test]
    fn background_pace_caps_compiler_jobs_during_active_play() {
        for (cores, expected_bg) in [(1, 1), (2, 1), (3, 1), (4, 2), (8, 2), (16, 2)] {
            for reason in [
                Reason::Requested,
                Reason::Played,
                Reason::Launch { again: false },
            ] {
                assert_eq!(
                    compiler_jobs(cores, 2, reason, Pace::Background),
                    expected_bg,
                    "cores={cores} reason={reason:?}"
                );
            }
        }
        assert_eq!(
            compiler_jobs(16, 2, Reason::Launch { again: false }, Pace::Full),
            16
        );
        // 16 cores -> default_shard_compile_jobs(16) == 14; split across 2 slots -> 7 each.
        assert_eq!(compiler_jobs(16, 2, Reason::Played, Pace::Full), 7);
        assert_eq!(compiler_jobs(16, 1, Reason::Played, Pace::Full), 14);
        assert_eq!(compiler_jobs(12, 2, Reason::Requested, Pace::Full), 5);
        assert_eq!(compiler_jobs(8, 2, Reason::Requested, Pace::Full), 4);
        assert_eq!(compiler_jobs(4, 2, Reason::Requested, Pace::Full), 2);
        assert_eq!(compiler_jobs(2, 2, Reason::Requested, Pace::Full), 1);
        assert_eq!(compiler_jobs(1, 2, Reason::Requested, Pace::Full), 1);
    }
}
