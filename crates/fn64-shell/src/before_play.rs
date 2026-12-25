//! What happens between starting a game and playing it when it has no native
//! build yet: the player waits for one, unless they say otherwise.
//!
//! A start the player attends never ends up on the dynamic engine unnoticed.
//! [`next`] says what a start that is not the native game does instead, and
//! [`Waiting`] is a game held back in the home window ([`crate::rom_drop`])
//! while [`AotManager`] compiles and tries it.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use fn64_ui::couch::{LaunchCard, LaunchStage};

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
    if !knobs.is_attended() || knobs.no_native || !knobs.native.automatic {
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
    knobs.no_build_first && knobs.native.automatic && knobs.is_attended()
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
}
