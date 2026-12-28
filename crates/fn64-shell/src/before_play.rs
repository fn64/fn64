//! What happens between starting a game and playing it when it has no native
//! build yet: the player waits for one, unless they say otherwise.
//!
//! A start the player attends never ends up on the dynamic engine unnoticed.
//! [`next`] says what a start that is not the native game does instead, and
//! [`Waiting`] is a game held back in the home window ([`crate::rom_drop`])
//! while [`AotManager`] compiles and tries it.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use fn64_ui::couch::{LaunchCard, LaunchRoute, LaunchStage};

use crate::aot_manager::{AotManager, NotNative, Phase};
use crate::cli::Knobs;
use crate::relaunch::StartedBy;

/// A ROM that was checked: [`crate::rom_drop::vet_rom`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VettedRom {
    /// Absolute, as the shelf names it.
    pub path: PathBuf,
    pub sha256: String,
}

/// What a start that is not the native game does.
#[derive(Debug, PartialEq, Eq)]
pub enum Next {
    /// Play on the dynamic engine, telling the player this if they did not
    /// choose it.
    Dynamic(Option<String>),
    /// Hold the game back until its native build is there.
    BuildFirst,
}

pub fn next(knobs: &Knobs, why: &NotNative, engine: Result<(), String>) -> Next {
    if !knobs.is_attended()
        || knobs.no_native
        || knobs.patch.is_some()
        || knobs.memory_rules.is_some()
        || !knobs.native.automatic
    {
        return Next::Dynamic(None);
    }
    let note = |why: &str| Next::Dynamic(Some(format!("Playing on the dynamic engine: {why}.")));
    match (why, engine) {
        (NotNative::Declined, _) => Next::Dynamic(None),
        (NotNative::CrashedEarly, _) => note("the native version crashed early last time"),
        (NotNative::Unknown(error), _) => note(error),
        (NotNative::NoBuild, _) if knobs.no_build_first => Next::Dynamic(None),
        (NotNative::NoBuild, Err(error)) => note(&error),
        (NotNative::NoBuild, Ok(())) => Next::BuildFirst,
    }
}

/// Whether the player plays `--rom` instead of waiting, and still wants its
/// native build: it is then compiled beside the game.
pub fn builds_beside(knobs: &Knobs) -> bool {
    knobs.no_build_first && knobs.patch.is_none() && knobs.native.automatic && knobs.is_attended()
}

/// Owned launch route preview computed for one shelf card before clicking Play.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchPlan {
    Unknown,
    CachedNative,
    BuildAndWait,
    BuildingAndWait,
    TrialAndWait,
    FailedPrompt {
        reason: String,
    },
    Dynamic {
        reason: String,
        background_note: Option<String>,
    },
    InRoom,
}

impl LaunchPlan {
    pub fn as_ui(&self) -> LaunchRoute<'_> {
        match self {
            Self::Unknown => LaunchRoute::Unknown,
            Self::CachedNative => LaunchRoute::CachedNative,
            Self::BuildAndWait => LaunchRoute::BuildAndWait,
            Self::BuildingAndWait => LaunchRoute::BuildingAndWait,
            Self::TrialAndWait => LaunchRoute::TrialAndWait,
            Self::FailedPrompt { reason } => LaunchRoute::FailedPrompt {
                reason: reason.as_str(),
            },
            Self::Dynamic {
                reason,
                background_note,
            } => LaunchRoute::Dynamic {
                reason: reason.as_str(),
                background_note: background_note.as_deref(),
            },
            Self::InRoom => LaunchRoute::InRoom,
        }
    }
}

/// Compute the expected launch route for a shelf entry before clicking Play.
///
/// Mirrors [`next`], [`crate::aot_manager::choose_start`], and
/// [`crate::rom_drop`]'s start policy so the shelf card accurately tells the
/// player whether a cached native binary, a compile/trial wait, or dynamic
/// fallback will happen—and never promises live migration mid-session.
pub fn plan_launch(
    phase: Option<&Phase>,
    crashed_early: bool,
    automatic: Option<bool>,
    engine_unavailable: Option<&str>,
    in_room: bool,
    available: bool,
) -> LaunchPlan {
    if !available {
        return LaunchPlan::Unknown;
    }
    if in_room {
        return LaunchPlan::InRoom;
    }
    match phase {
        Some(Phase::Ready) if crashed_early => LaunchPlan::Dynamic {
            reason: "Native build crashed early last time — next launch uses Dynamic, then tries Native again.".to_owned(),
            background_note: None,
        },
        Some(Phase::Ready) => LaunchPlan::CachedNative,
        Some(Phase::Declined) => LaunchPlan::Dynamic {
            reason: "Instant Play chosen for this game (cached native build kept ready).".to_owned(),
            background_note: Some("Use \"Use Native\" to launch natively next time.".to_owned()),
        },
        Some(Phase::Failed(reason)) => {
            if automatic == Some(true) {
                LaunchPlan::FailedPrompt {
                    reason: reason.clone(),
                }
            } else {
                LaunchPlan::Dynamic {
                    reason: format!("Native build failed ({reason}) — starts immediately on Dynamic."),
                    background_note: engine_unavailable
                        .is_none()
                        .then(|| "Use Compile Native to retry.".to_owned()),
                }
            }
        }
        _ if engine_unavailable.is_some() => LaunchPlan::Dynamic {
            reason: format!(
                "Native engine unavailable ({}) — starts on Dynamic.",
                engine_unavailable.unwrap_or_default()
            ),
            background_note: None,
        },
        Some(Phase::Queued | Phase::Discovering | Phase::Compiling) => {
            if automatic == Some(true) {
                LaunchPlan::BuildingAndWait
            } else {
                LaunchPlan::Dynamic {
                    reason: "Native build in progress — starts on Dynamic now.".to_owned(),
                    background_note: Some(
                        "Applies after a restart once compiled and tested (never switched mid-session)."
                            .to_owned(),
                    ),
                }
            }
        }
        Some(Phase::Untried | Phase::TrialQueued | Phase::Trying) => {
            if automatic == Some(true) {
                LaunchPlan::TrialAndWait
            } else {
                LaunchPlan::Dynamic {
                    reason: "Native build awaits testing — starts on Dynamic now.".to_owned(),
                    background_note: Some(
                        "Tests run when no game is playing; applies after a restart.".to_owned(),
                    ),
                }
            }
        }
        Some(Phase::InstantReady) => {
            if automatic == Some(true) {
                LaunchPlan::BuildAndWait
            } else {
                LaunchPlan::Dynamic {
                    reason: "Automatic native builds are off — starts immediately on Dynamic."
                        .to_owned(),
                    background_note: Some(
                        "Use Compile Native to build for a future restart.".to_owned(),
                    ),
                }
            }
        }
        None => LaunchPlan::Unknown,
    }
}

/// A game that starts by itself once its native build is ready.
#[derive(Debug)]
pub struct Waiting {
    pub rom: VettedRom,
    pub started_by: StartedBy,
    title: String,
    since: Instant,
    /// Why it is not coming, if so.
    stopped: Option<String>,
    /// The whole seconds last painted.
    painted: Option<u64>,
}

impl Waiting {
    /// Ask for the native build of `rom` before any other.
    pub fn begin(native: &AotManager, rom: VettedRom, started_by: StartedBy) -> Self {
        native.launch(rom.path.clone(), false);
        let title = rom.path.file_stem().unwrap_or(rom.path.as_os_str());
        Self {
            title: title.to_string_lossy().into_owned(),
            rom,
            started_by,
            since: Instant::now(),
            stopped: None,
            painted: None,
        }
    }

    /// Catch up with the build. Returns whether the game can start.
    pub fn follow(&mut self, native: &AotManager) -> bool {
        if self.stopped.is_some() {
            return false;
        }
        match native.phase(&self.rom.path) {
            Some(phase) if phase.is_ready() => return true,
            Some(Phase::Failed(reason)) => self.stopped = Some(reason),
            // Nobody works on it any more: another window was told to stop it.
            None | Some(Phase::InstantReady | Phase::Untried) => {
                self.stopped = Some("its native build was stopped".to_owned());
            }
            Some(_) => {}
        }
        false
    }

    /// The player gives a build that failed another chance.
    pub fn retry(&mut self, native: &AotManager) {
        native.launch(self.rom.path.clone(), true);
        (self.since, self.stopped, self.painted) = (Instant::now(), None, None);
    }

    /// The player does not want to play it now. Its build ends too, but one
    /// that is already over keeps its reason, and another window's is not ours.
    pub fn cancel(mut self, native: &AotManager) {
        // The build can fail after the last look and before this click.
        self.follow(native);
        if self.stopped.is_none() {
            native.stop(&self.rom.path);
        }
    }

    fn elapsed(&self, now: Instant) -> Duration {
        Duration::from_secs(now.duration_since(self.since).as_secs())
    }

    /// Whether the time on the card is another one since the last call.
    pub fn take_tick(&mut self, now: Instant) -> bool {
        let seconds = self.elapsed(now).as_secs();
        self.stopped.is_none() && self.painted.replace(seconds) != Some(seconds)
    }

    pub fn card<'a>(&'a self, phase: Option<&'a Phase>, now: Instant) -> LaunchCard<'a> {
        LaunchCard {
            title: &self.title,
            stage: match &self.stopped {
                Some(reason) => LaunchStage::Stopped { reason },
                None => LaunchStage::Building {
                    step: phase.map(Phase::to_ui).unwrap_or_default(),
                    elapsed: self.elapsed(now),
                },
            },
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::aot_manager::tests::{all_gone, until, Bench, BUILT, WAIT};
    use crate::aot_manager::Start;
    use clap::Parser as _;
    use fn64_ui::couch::NativeStatus;

    fn knobs(args: &[&str], file: &str) -> Knobs {
        let args = ["fn64", "--rom", "/a.z64"].iter().chain(args);
        let file = toml::from_str(file).unwrap();
        Knobs::resolve(crate::cli::Cli::parse_from(args), Some(file), |_| None)
    }

    fn vetted(rom: PathBuf) -> VettedRom {
        VettedRom {
            sha256: crate::aot_manager::rom_sha256(&rom).unwrap(),
            path: rom,
        }
    }

    fn begin(native: &AotManager, rom: &VettedRom) -> Waiting {
        Waiting::begin(native, rom.clone(), StartedBy::Player)
    }

    fn stage(waiting: &Waiting, native: &AotManager) -> String {
        let phase = native.phase(&waiting.rom.path);
        match waiting.card(phase.as_ref(), Instant::now()).stage {
            LaunchStage::Building { step, .. } => format!("building: {}", step.label().unwrap()),
            LaunchStage::Stopped { reason } => format!("stopped: {reason}"),
        }
    }

    #[test]
    fn an_attended_start_builds_first_and_never_turns_dynamic_unnoticed() {
        let default = knobs(&[], "");
        assert_eq!(
            next(&default, &NotNative::NoBuild, Ok(())),
            Next::BuildFirst
        );
        assert_eq!(
            next(&knobs(&["--players-game"], ""), &NotNative::NoBuild, Ok(())),
            Next::BuildFirst
        );
        for (why, engine, said) in [
            (NotNative::NoBuild, Err("no engine".to_owned()), "no engine"),
            (NotNative::CrashedEarly, Ok(()), "crashed early"),
            (NotNative::Unknown("denied".to_owned()), Ok(()), "denied"),
        ] {
            let Next::Dynamic(Some(note)) = next(&default, &why, engine) else {
                panic!("{why:?} is not said");
            };
            assert!(note.contains(said), "{note}");
        }
    }

    #[test]
    fn what_the_player_or_a_script_chose_is_dynamic_at_once() {
        let at_once = |knobs: &Knobs, why: &NotNative| {
            assert_eq!(next(knobs, why, Ok(())), Next::Dynamic(None), "{why:?}");
        };
        at_once(&knobs(&[], ""), &NotNative::Declined);
        for args in [
            &["--no-native"][..],
            &["--no-build-first"],
            &["--memory-rules=/tmp/rules.gs"],
            &["--input-probe=KeyA"],
            &["--perf-report=/x"],
            &["--perf-probe=off"],
            &["--frame-dump=/x"],
            &["--controller-replay=/x"],
            &["--replay-flight=/x", "--export-video=/x.mp4"],
        ] {
            at_once(&knobs(args, ""), &NotNative::NoBuild);
        }
        let off = knobs(&[], "[native]\nautomatic = false");
        at_once(&off, &NotNative::NoBuild);
        let census = Knobs::resolve(
            crate::cli::Cli::parse_from(["fn64", "--rom", "/a.z64"]),
            None,
            |name| (name == "FN64_PUMP_CENSUS").then(|| "/x".to_owned()),
        );
        at_once(&census, &NotNative::NoBuild);
        // Another run that crashed is still said to a player who does not wait.
        assert!(matches!(
            next(
                &knobs(&["--no-build-first"], ""),
                &NotNative::CrashedEarly,
                Ok(())
            ),
            Next::Dynamic(Some(_))
        ));
    }

    #[test]
    fn only_a_player_who_did_not_wait_gets_a_build_beside_the_game() {
        let now = "--no-build-first";
        assert!(builds_beside(&knobs(&[now], "")));
        assert!(!builds_beside(&knobs(&[], "")));
        assert!(!builds_beside(&knobs(&[now, "--perf-report=/x"], "")));
        assert!(!builds_beside(&knobs(
            &[now],
            "[native]\nautomatic = false"
        )));
        assert!(!builds_beside(&knobs(&[now, "--patch", "mod.bps"], "")));
        assert_eq!(
            next(&knobs(&["--patch", "mod.bps"], ""), &NotNative::NoBuild, Ok(())),
            Next::Dynamic(None)
        );
    }

    #[test]
    fn a_game_without_a_build_waits_for_it_and_then_starts_natively() {
        let bench = Bench::new(&format!("{WAIT}game native\n{BUILT}"));
        let rom = vetted(bench.rom("a.z64", 1));
        let native = bench.without_a_game();
        assert!(matches!(
            bench.start(&rom.path),
            Start::Dynamic(NotNative::NoBuild)
        ));
        let mut waiting = begin(&native, &rom);
        until("started", || {
            assert!(!waiting.follow(&native));
            bench.count("started") == 2
        });
        assert!(stage(&waiting, &native).starts_with("building: "));
        assert!(matches!(
            bench.start(&rom.path),
            Start::Dynamic(NotNative::NoBuild)
        ));
        bench.touch("go");
        until("ready", || waiting.follow(&native));
        let Start::Become(launch) = bench.start(&rom.path) else {
            panic!("the game does not start natively");
        };
        launch.give_up();

        // The next start in any window finds it at once, without a build.
        let later = bench.without_a_game();
        let mut waiting = begin(&later, &rom);
        until("ready again", || waiting.follow(&later));
        assert_eq!(bench.count("started"), 2);
    }

    #[test]
    fn the_waited_for_build_takes_the_machine_from_the_others() {
        let bench = Bench::new(&format!(
            "echo $FN64_RECOMPILE_JOBS >> $B/jobs\n{WAIT}game native\n{BUILT}"
        ));
        let native = bench.without_a_game();
        let others = [1, 2].map(|fill| bench.rom(&format!("{fill}.z64"), fill));
        native.request(others.clone());
        until("others", || bench.count("started") == 4);
        let before = bench.pids();
        let mut waiting = begin(&native, &vetted(bench.rom("a.z64", 3)));
        until("alone", || all_gone(&before) && bench.count("started") == 6);
        for other in &others {
            assert_eq!(native.phase(other), Some(Phase::Queued));
        }
        let cores = std::thread::available_parallelism().unwrap().get();
        let jobs = bench.lines("jobs");
        assert_eq!(jobs.last(), Some(&cores.to_string()), "{jobs:?}");
        assert!(jobs[0].parse::<usize>().unwrap() <= cores.div_ceil(2));
        bench.touch("go");
        until("ready", || waiting.follow(&native));
        until("the others go on", || {
            others
                .iter()
                .all(|rom| native.phase(rom) == Some(Phase::Ready))
        });
    }

    #[test]
    fn a_failed_build_is_said_and_built_again_only_on_request() {
        let bench = Bench::new(&format!(
            "echo x >> $B/runs\n[ -e $B/fixed ] || exit 3\ngame native\n{BUILT}"
        ));
        let rom = vetted(bench.rom("a.z64", 1));
        for _ in 0..2 {
            let native = bench.without_a_game();
            let mut waiting = begin(&native, &rom);
            until("failure", || {
                assert!(!waiting.follow(&native));
                stage(&waiting, &native).starts_with("stopped: ")
            });
            assert!(stage(&waiting, &native).contains("compiler error"));
            assert!(!waiting.take_tick(Instant::now()), "nothing moves");
        }
        assert_eq!(bench.count("runs"), 1, "another click is not another build");

        let native = bench.without_a_game();
        let mut waiting = begin(&native, &rom);
        until("failure", || {
            waiting.follow(&native);
            stage(&waiting, &native).starts_with("stopped: ")
        });
        bench.touch("fixed");
        waiting.retry(&native);
        assert!(stage(&waiting, &native).starts_with("building: "));
        until("ready", || waiting.follow(&native));
        assert_eq!(bench.count("runs"), 2);
    }

    #[test]
    fn dismissing_a_failed_build_keeps_its_reason_and_leaves_other_windows_alone() {
        for noticed in [true, false] {
            let bench = Bench::new(&format!(
                "[ -e $B/fixed ] || exit 3\n{WAIT}game native\n{BUILT}"
            ));
            let rom = vetted(bench.rom("a.z64", 1));
            let [native, other] = [(); 2].map(|()| bench.without_a_game());
            let failed = || matches!(native.phase(&rom.path), Some(Phase::Failed(_)));
            let mut waiting = begin(&native, &rom);
            until("failure", failed);
            if noticed {
                assert!(!waiting.follow(&native));
                assert!(stage(&waiting, &native).starts_with("stopped: "));
            }
            bench.touch("fixed");
            other.launch(rom.path.clone(), true);
            until("started", || bench.count("started") == 2);

            waiting.cancel(&native);
            assert!(failed(), "{:?}", native.phase(&rom.path));
            assert!(!bench.told_to_stop(&native, &rom.path));
            bench.touch("go");
            until("ready", || other.phase(&rom.path) == Some(Phase::Ready));
        }
    }

    #[test]
    fn cancelling_and_closing_end_the_build_and_its_processes() {
        for closes in [false, true] {
            let bench = Bench::new(&format!("{WAIT}game native\n{BUILT}"));
            let rom = vetted(bench.rom("a.z64", 1));
            let native = bench.without_a_game();
            let waiting = begin(&native, &rom);
            until("started", || bench.count("started") == 2);
            if closes {
                // The next home window goes on with it.
                assert_eq!(native.shutdown(), [rom.path.clone()]);
            } else {
                waiting.cancel(&native);
                assert_eq!(native.phase(&rom.path), Some(Phase::InstantReady));
                assert!(native.shutdown().is_empty());
            }
            until("gone", || all_gone(&bench.pids()));
            assert!(matches!(
                bench.start(&rom.path),
                Start::Dynamic(NotNative::NoBuild)
            ));
        }
    }

    #[test]
    fn a_build_stopped_by_another_window_does_not_leave_this_one_waiting() {
        let bench = Bench::new(&format!("{WAIT}game native\n{BUILT}"));
        let rom = vetted(bench.rom("a.z64", 1));
        let native = bench.without_a_game();
        let mut waiting = begin(&native, &rom);
        until("started", || bench.count("started") == 2);
        bench.without_a_game().stop(&rom.path);
        until("told", || {
            assert!(!waiting.follow(&native));
            stage(&waiting, &native).starts_with("stopped: ")
        });
        until("gone", || all_gone(&bench.pids()));
        bench.touch("go");
        waiting.retry(&native);
        until("ready", || waiting.follow(&native));
    }

    #[test]
    fn the_card_counts_the_seconds_of_the_wait() {
        let bench = Bench::new(WAIT);
        let rom = vetted(bench.rom("Some Game.z64", 1));
        let native = bench.without_a_game();
        let mut waiting = begin(&native, &rom);
        let at = |seconds: u64| waiting.since + Duration::from_millis(seconds * 1000 + 300);
        let [start, soon, later] = [at(0), at(0) + Duration::from_millis(500), at(75)];
        let card = waiting.card(Some(&Phase::Compiling), later);
        assert_eq!(card.title, "Some Game");
        assert_eq!(
            card.stage,
            LaunchStage::Building {
                step: NativeStatus::Compiling,
                elapsed: Duration::from_secs(75)
            }
        );
        assert!(waiting.take_tick(start));
        assert!(!waiting.take_tick(soon));
        assert!(waiting.take_tick(later));
    }

    #[test]
    fn launch_route_plan_covers_missing_engine_cold_build_cached_hit_and_early_crash() {
        use crate::aot_manager::Shelved;
        use crate::aot_policy::Source;

        // 1. Missing engine without a cached build -> Dynamic fallback citing reason.
        let missing = plan_launch(
            None,
            false,
            None,
            Some("the native engine is not installed"),
            false,
            true,
        );
        assert!(matches!(
            missing,
            LaunchPlan::Dynamic {
                ref reason,
                background_note: None
            } if reason.contains("not installed")
        ));
        assert!(!missing.as_ui().expects_wait());

        // 2. Cold build: automatic ON waits with Play-on-Dynamic option; OFF goes Dynamic now.
        let cold_auto = plan_launch(
            Some(&Phase::InstantReady),
            false,
            Some(true),
            None,
            false,
            true,
        );
        assert_eq!(cold_auto, LaunchPlan::BuildAndWait);
        assert!(cold_auto.as_ui().expects_wait());
        assert!(cold_auto.as_ui().can_play_dynamic_now());

        let cold_manual = plan_launch(
            Some(&Phase::InstantReady),
            false,
            Some(false),
            None,
            false,
            true,
        );
        assert!(matches!(
            cold_manual,
            LaunchPlan::Dynamic {
                background_note: Some(_),
                ..
            }
        ));
        assert!(!cold_manual.as_ui().expects_wait());

        // 3. In-progress build & untried build respect automatic and never promise live migration.
        assert_eq!(
            plan_launch(Some(&Phase::Compiling), false, Some(true), None, false, true),
            LaunchPlan::BuildingAndWait
        );
        assert_eq!(
            plan_launch(Some(&Phase::TrialQueued), false, Some(true), None, false, true),
            LaunchPlan::TrialAndWait
        );
        let manual_building = plan_launch(
            Some(&Phase::Compiling),
            false,
            Some(false),
            None,
            false,
            true,
        );
        assert!(matches!(
            manual_building,
            LaunchPlan::Dynamic {
                background_note: Some(ref note),
                ..
            } if note.contains("restart")
        ));

        // 4. Online room restriction takes precedence over solo launch routes.
        assert_eq!(
            plan_launch(Some(&Phase::Ready), false, Some(true), None, true, true),
            LaunchPlan::InRoom
        );

        // 5. Real fake-build end-to-end verification: cold -> cached hit -> missing compiler
        //    still cached -> single early crash -> second early crash ruled out.
        let bench = Bench::new(&format!("game native\n{BUILT}"));
        let rom = bench.rom("route_test.z64", 7);
        let shelved = vec![Shelved {
            path: rom.clone(),
            source: Source::Played,
        }];

        // Cold build with automatic ON -> finishes to Ready (cached hit).
        let native = bench.without_a_game();
        native.shelve(shelved.clone());
        until("cached ready", || native.phase(&rom) == Some(Phase::Ready));
        assert!(!native.crashed_early(&rom));
        assert_eq!(
            plan_launch(
                native.phase(&rom).as_ref(),
                native.crashed_early(&rom),
                native.automatic(),
                native.unavailable(),
                false,
                true,
            ),
            LaunchPlan::CachedNative
        );

        // Even when the compiler engine is later missing, the cached native build still launches.
        let no_compiler = bench.without_a_compiler();
        no_compiler.shelve(shelved.clone());
        until("cached without compiler", || {
            no_compiler.phase(&rom) == Some(Phase::Ready)
        });
        assert_eq!(
            plan_launch(
                no_compiler.phase(&rom).as_ref(),
                no_compiler.crashed_early(&rom),
                no_compiler.automatic(),
                no_compiler.unavailable(),
                false,
                true,
            ),
            LaunchPlan::CachedNative
        );

        // Simulate a single early crash: start the cached build, then drop its marker lock
        // without removing the marker file (mimicking a process killed/crashed in minute 1).
        let Start::Become(launch) = bench.start(&rom) else {
            panic!("expected cached native launch");
        };
        drop(launch);

        // Fresh shelf scan sees the early crash without mutating cache state.
        let after_crash = bench.without_a_game();
        after_crash.shelve(shelved.clone());
        until("scan after first early crash", || {
            after_crash.phase(&rom) == Some(Phase::Ready) && after_crash.crashed_early(&rom)
        });
        let crash_plan = plan_launch(
            after_crash.phase(&rom).as_ref(),
            after_crash.crashed_early(&rom),
            after_crash.automatic(),
            after_crash.unavailable(),
            false,
            true,
        );
        assert!(
            matches!(
                crash_plan,
                LaunchPlan::Dynamic { ref reason, .. } if reason.contains("crashed early")
            ),
            "unexpected plan after early crash: {crash_plan:?}"
        );

        // Consuming that next launch indeed falls back to Dynamic(CrashedEarly).
        assert!(matches!(
            bench.start(&rom),
            Start::Dynamic(crate::aot_manager::NotNative::CrashedEarly)
        ));

        // Second early crash condemns the build -> Failed(CRASHED_TWICE).
        // Under automatic builds, clicking Play stops at the Retry/Dynamic prompt
        // (`FailedPrompt`), whereas with automatic off Play launches directly on Dynamic.
        let Start::Become(second_launch) = bench.start(&rom) else {
            panic!("launch after dynamic fallback should try native again");
        };
        drop(second_launch);
        let after_second = bench.without_a_game();
        after_second.shelve(shelved);
        until("scan after second early crash", || {
            matches!(after_second.phase(&rom), Some(Phase::Failed(_)))
        });
        let second_plan_auto = plan_launch(
            after_second.phase(&rom).as_ref(),
            after_second.crashed_early(&rom),
            after_second.automatic(),
            after_second.unavailable(),
            false,
            true,
        );
        assert!(
            matches!(
                second_plan_auto,
                LaunchPlan::FailedPrompt { ref reason } if reason.contains("crashed twice")
            ),
            "unexpected plan after second crash (automatic on): {second_plan_auto:?}"
        );
        assert!(
            second_plan_auto.as_ui().can_play_dynamic_now(),
            "failed build under automatic must offer direct Play on Dynamic shortcut"
        );
        let second_plan_manual = plan_launch(
            after_second.phase(&rom).as_ref(),
            after_second.crashed_early(&rom),
            Some(false),
            after_second.unavailable(),
            false,
            true,
        );
        assert!(
            matches!(
                second_plan_manual,
                LaunchPlan::Dynamic { ref reason, .. } if reason.contains("crashed twice")
            ),
            "unexpected plan after second crash (automatic off): {second_plan_manual:?}"
        );
        assert!(!second_plan_manual.as_ui().can_play_dynamic_now());
    }
}
