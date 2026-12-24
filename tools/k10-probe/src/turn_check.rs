//! Counts every native and dynamic turn of a field run, and voids the run if
//! the runtime counted a turn that no tap saw (#1122).
//!
//! Two counters of the runtime are the reference. [`measure_cpu_run`] counts
//! native turns that retired something or were declined, and dynamic turns. The
//! dispatch census counts the turns of both lanes, which leaves the native turns
//! that were refused.

mod compare;

pub use compare::{describe, BankTable};

use crate::Finished;
use fn64_abi::recompiled::{
    dispatch_census_turns, set_dynamic_turn_observer, take_counter_loop_turns, DynamicTurnEnd,
    DynamicTurnObserver, DynamicTurnStart,
};
use fn64_cpu_runtime::{
    measure_cpu_run, BlockExit, BlockRun, CpuFault, CpuFaultKind, CpuRunCounts,
    DynamicMappedErrorV1, ExecutionKey, GeneratedBankFn, InstructionBudget, Rdram, RecompContext,
};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Seen {
    /// Native turns that retired at least one instruction.
    native_ran: u64,
    /// Entries that no native turn starts at.
    native_declined: u64,
    /// Native turns that retired nothing for another reason.
    native_refused: u64,
    dynamic: u64,
    /// Turns that the dynamic lane admitted a block for, with or without room.
    dynamic_admitted: u64,
    /// Dynamic turns whose first instruction could not be fetched. The
    /// dispatcher doesn't count them.
    dynamic_unfetched: u64,
    /// Turns of either lane that only asked for a larger budget. The dispatcher
    /// doesn't count them.
    no_room: u64,
    /// Turns that started inside another one.
    nested: u64,
    /// All native turns, by bank.
    banks: BTreeMap<u64, u64>,
    open: Option<ExecutionKey>,
    dynamic_budget: Option<InstructionBudget>,
}

impl Seen {
    fn enter(&mut self, entry: ExecutionKey) {
        self.nested += u64::from(self.open.replace(entry).is_some());
    }

    fn native(&mut self, entry: ExecutionKey, budget: InstructionBudget, run: BlockRun) {
        self.open = None;
        *self.banks.entry(entry.bank.get()).or_default() += 1;
        let declined = BlockExit::Fault(CpuFault {
            at: entry,
            kind: CpuFaultKind::MissingAotEntry,
        });
        let count = if run.instructions > 0 {
            &mut self.native_ran
        } else if run.exit == declined {
            &mut self.native_declined
        } else if has_no_room(entry, budget, run) {
            &mut self.no_room
        } else {
            &mut self.native_refused
        };
        *count += 1;
    }

    fn dynamic(&mut self, end: Result<DynamicTurnEnd, &DynamicMappedErrorV1>) {
        self.open = None;
        let budget = self.dynamic_budget.take();
        self.dynamic_admitted += u64::from(end.is_ok_and(|end| end.admitted));
        let count = match end {
            Err(_) => &mut self.dynamic_unfetched,
            Ok(DynamicTurnEnd { entry, run, .. })
                if budget.is_some_and(|budget| has_no_room(entry, budget, run)) =>
            {
                &mut self.no_room
            }
            Ok(_) => &mut self.dynamic,
        };
        *count += 1;
    }

    /// What the taps and the runtime disagree about. `counter_loop` turns were
    /// retired in batches past the taps. Each kind of turn has its own line: the
    /// admitted dynamic turns pin the dynamic share of the turns of both lanes, and
    /// so the refused native turns too.
    fn gaps(&self, runtime: &CpuRunCounts, counter_loop: u64, turns: u64) -> Vec<String> {
        let native_ran = runtime.verified_aot_entries + runtime.unidentified_runner_entries;
        let both = self.native_ran + self.native_declined + self.native_refused + self.dynamic;
        let mut gaps: Vec<_> = [
            ("native turns that ran", self.native_ran, native_ran),
            (
                "native turns declined",
                self.native_declined,
                runtime.declined_turns,
            ),
            (
                "dynamic turns, batches included",
                self.dynamic_admitted + counter_loop,
                runtime.dynamic_mapped_entries,
            ),
            ("turns of both lanes", both, turns),
            ("nested turns", self.nested, 0),
        ]
        .into_iter()
        .filter(|(_, seen, counted)| seen != counted)
        .map(|(what, seen, counted)| format!("{what}: taps {seen}, runtime {counted}"))
        .collect();
        if turns == 0 {
            gaps.push("the run took no turn".to_owned());
        }
        gaps
    }
}

/// A pair doesn't fit the budget that is left.
fn has_no_room(entry: ExecutionKey, budget: InstructionBudget, run: BlockRun) -> bool {
    run == BlockRun::new(BlockExit::Checkpoint(entry), 0)
        && !budget.can_fit(0, InstructionBudget::CONTROL_TRANSFER_INSTRUCTIONS)
}

thread_local! {
    static SEEN: RefCell<Seen> = RefCell::default();
    static CHOICE: Cell<Option<compare::Choice>> = const { Cell::new(None) };
    static OPTIONS: RefCell<compare::Options> = RefCell::default();
    static END: Cell<Option<End>> = const { Cell::new(None) };
    /// The entry of the dynamic turn that runs.
    static DYNAMIC: Cell<Option<ExecutionKey>> = const { Cell::new(None) };
}

static FIELD: AtomicU64 = AtomicU64::new(0);

/// How far the game is.
pub(crate) fn set_field(field: u64) {
    FIELD.store(field, Relaxed);
}

/// Compare the turns that `choice` names with the dynamic lane.
pub(crate) fn compare(choice: &str) {
    let choice = choice
        .parse()
        .expect("--turn-cases LIMIT[,CALLS[,nolater]]");
    CHOICE.set(Some(choice));
}

/// Write every case to `path`.
pub(crate) fn list(path: &str) {
    OPTIONS.with_borrow_mut(|options| options.list = Some(path.into()));
}

/// Save the state in front of one case, `NUMBER=FOLDER`.
pub(crate) fn save(case: &str) {
    let (number, folder) = case.split_once('=').expect("--turn-save NUMBER=FOLDER");
    let number = number.parse().expect("--turn-save NUMBER=FOLDER");
    OPTIONS.with_borrow_mut(|options| options.save = Some((number, folder.into())));
}

/// Called once the arguments are read.
pub(crate) fn start_comparing() {
    if let Some(choice) = CHOICE.take() {
        compare::start(choice, OPTIONS.take(), || FIELD.load(Relaxed));
    }
}

/// How a run with a valid verdict ends that isn't clean.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum End {
    /// Turns differ. The record and the trace stay.
    Found = 3,
    /// More turns were skipped than the rule allows, or one form every time.
    Skipped = 4,
}

/// Exit with the code of a run that isn't clean. Its outputs are written.
pub(crate) fn exit_unless_clean() {
    if let Some(end) = END.take() {
        eprintln!("[turn-check] this run ends with {end:?}");
        std::process::exit(end as i32);
    }
}

/// Run a turn of a generated bank. The generated driver calls every bank
/// through this function.
pub fn native(
    runner: GeneratedBankFn,
    entry: ExecutionKey,
    budget: InstructionBudget,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
) -> BlockRun {
    compare::before_first_turn();
    SEEN.with_borrow_mut(|seen| seen.enter(entry));
    let run = compare::native(entry, budget, ctx, mem, |ctx, mem| {
        runner(entry, budget, ctx, mem)
    });
    SEEN.with_borrow_mut(|seen| seen.native(entry, budget, run));
    run
}

fn dynamic_enter(start: DynamicTurnStart, ctx: &RecompContext, mem: &Rdram<'_>) {
    compare::before_first_turn();
    SEEN.with_borrow_mut(|seen| {
        seen.enter(start.attempted);
        seen.dynamic_budget = Some(start.budget);
    });
    DYNAMIC.set(Some(start.attempted));
    compare::dynamic_enter(start.attempted, start.budget, ctx, mem);
}

fn dynamic_leave(
    end: Result<DynamicTurnEnd, &DynamicMappedErrorV1>,
    ctx: &RecompContext,
    mem: &Rdram<'_>,
) {
    let attempted = DYNAMIC.take().expect("a dynamic turn ends that started");
    let ran = match end {
        Ok(end) => Some((end.entry, end.run)),
        Err(&DynamicMappedErrorV1::Fetch {
            fault,
            attempted_instructions,
        }) => Some((
            attempted,
            BlockRun::new(BlockExit::Fault(fault), attempted_instructions),
        )),
        Err(_) => None,
    };
    compare::dynamic_leave(attempted, ran, ctx, mem);
    SEEN.with_borrow_mut(|seen| seen.dynamic(end));
}

/// Run `probe` with both taps in place. Panics, so that the process fails, if a
/// turn went past them. Nothing that could pass for a result is left then.
pub(crate) fn run(probe: impl FnOnce() -> Finished) -> Finished {
    let census = || dispatch_census_turns().expect("a turn-check run needs FN64_DISPATCH_CENSUS=1");
    census();
    SEEN.take();
    take_counter_loop_turns();
    set_dynamic_turn_observer(Some(DynamicTurnObserver {
        enter: dynamic_enter,
        leave: dynamic_leave,
    }));
    let (finished, receipt) = measure_cpu_run(probe);
    set_dynamic_turn_observer(None);
    let (seen, counter_loop) = (SEEN.take(), take_counter_loop_turns());
    println!(
        "[turn-check] {seen:?} counter_loop={counter_loop} runtime={:?} census={}",
        receipt.counts(),
        census()
    );
    let mut gaps = seen.gaps(receipt.counts(), counter_loop, census());
    let outcome = compare::finish();
    gaps.extend(outcome.error);
    if let Some(list) = outcome.list.filter(|_| !gaps.is_empty()) {
        list.set_len(0)
            .expect("empty the --turn-list of a void run");
    }
    END.set(outcome.end);
    finished.unless(&gaps)
}

impl Finished {
    /// `self` if there are no `gaps`. Otherwise its outputs stay empty.
    fn unless(self, gaps: &[String]) -> Self {
        if !gaps.is_empty() {
            self.void();
            panic!("turn-check: this run is void: {gaps:?}");
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_cpu_runtime::{
        BankId, BlockProgram, CodeBank, GeneratedBankRunner, GuestPc, ProgramArtifactIdentity,
    };

    const FIRST: ExecutionKey = ExecutionKey::new(BankId::new(1), GuestPc::new(0x8000_1000));
    const SECOND: ExecutionKey = ExecutionKey::new(BankId::new(2), GuestPc::new(0x8000_2000));

    fn first(
        _: ExecutionKey,
        _: InstructionBudget,
        _: &mut RecompContext,
        _: &mut Rdram<'_>,
    ) -> BlockRun {
        BlockRun::new(BlockExit::Transfer(SECOND), 2)
    }

    fn second(
        _: ExecutionKey,
        _: InstructionBudget,
        _: &mut RecompContext,
        _: &mut Rdram<'_>,
    ) -> BlockRun {
        BlockRun::new(BlockExit::Yield(SECOND), 1)
    }

    fn first_tapped(
        entry: ExecutionKey,
        budget: InstructionBudget,
        ctx: &mut RecompContext,
        mem: &mut Rdram<'_>,
    ) -> BlockRun {
        native(first, entry, budget, ctx, mem)
    }

    fn second_tapped(
        entry: ExecutionKey,
        budget: InstructionBudget,
        ctx: &mut RecompContext,
        mem: &mut Rdram<'_>,
    ) -> BlockRun {
        native(second, entry, budget, ctx, mem)
    }

    /// Run a program of two banks, one after the other.
    fn gaps(runners: [GeneratedBankFn; 2]) -> (Seen, Vec<String>) {
        let mut program = BlockProgram::new();
        for (key, runner) in [FIRST, SECOND].into_iter().zip(runners) {
            program
                .register(
                    CodeBank::new(key.bank, key.pc, vec![0; 2]).unwrap(),
                    GeneratedBankRunner::new_with_artifact_identity(
                        key.bank,
                        runner,
                        ProgramArtifactIdentity::new([1; 32]),
                    ),
                )
                .unwrap();
        }
        let mut storage = vec![0; 0x3000];
        SEEN.take();
        let (run, receipt) = measure_cpu_run(|| {
            program
                .dispatch(
                    FIRST,
                    InstructionBudget::new(64).unwrap(),
                    &mut RecompContext::new(),
                    &mut Rdram::new(&mut storage),
                    &mut |_: BankId, _: GuestPc| -> Result<ExecutionKey, CpuFault> {
                        unreachable!("both exits name their target")
                    },
                )
                .unwrap()
        });
        let seen = SEEN.take();
        let gaps = seen.gaps(receipt.counts(), 0, u64::from(run.blocks));
        (seen, gaps)
    }

    #[test]
    fn a_run_is_void_if_one_bank_goes_past_the_tap() {
        let (seen, none) = gaps([first_tapped, second_tapped]);
        assert_eq!(none, Vec::<String>::new());
        assert_eq!(seen.banks, BTreeMap::from([(1, 1), (2, 1)]));
        let untapped: [[GeneratedBankFn; 2]; 3] = [
            [first_tapped, second],
            [first, second_tapped],
            [first, second],
        ];
        for runners in untapped {
            assert_eq!(
                gaps(runners).1.len(),
                2,
                "native turns, and turns of both lanes"
            );
        }
    }

    #[test]
    fn a_missed_turn_of_any_kind_is_a_gap() {
        let whole = Seen {
            native_ran: 5,
            native_declined: 4,
            native_refused: 3,
            dynamic: 2,
            // One of them had no room.
            dynamic_admitted: 3,
            // The runtime counts none of these.
            dynamic_unfetched: 7,
            no_room: 6,
            ..Seen::default()
        };
        let runtime = CpuRunCounts {
            verified_aot_entries: 5,
            declined_turns: 4,
            // The admitted ones, and 100 in batches.
            dynamic_mapped_entries: 103,
            ..CpuRunCounts::default()
        };
        assert_eq!(whole.gaps(&runtime, 100, 14), Vec::<String>::new());
        assert_eq!(whole.gaps(&runtime, 99, 14).len(), 1);
        let missed: [fn(&mut Seen); 8] = [
            |seen| seen.native_ran -= 1,
            |seen| seen.native_declined -= 1,
            |seen| seen.native_refused -= 1,
            |seen| (seen.dynamic, seen.dynamic_admitted) = (1, 2),
            // Errors that cancel out in the sum of both lanes.
            |seen| (seen.native_refused, seen.dynamic, seen.dynamic_admitted) = (4, 1, 2),
            |seen| (seen.native_refused, seen.dynamic, seen.dynamic_admitted) = (2, 3, 4),
            |seen| (seen.dynamic, seen.no_room) = (1, 7),
            |seen| seen.nested += 1,
        ];
        for change in missed {
            let mut seen = whole.clone();
            change(&mut seen);
            assert!(!seen.gaps(&runtime, 100, 14).is_empty(), "{seen:?}");
        }
        let empty = Seen::default().gaps(&CpuRunCounts::default(), 0, 0);
        assert_eq!(empty, ["the run took no turn"]);
    }

    #[test]
    fn a_turn_without_room_or_without_an_entry_has_its_own_count() {
        let budget = |instructions| InstructionBudget::new(instructions).unwrap();
        let wait = BlockRun::new(BlockExit::Checkpoint(FIRST), 0);
        let decline = |at| {
            let kind = CpuFaultKind::MissingAotEntry;
            BlockRun::new(BlockExit::Fault(CpuFault { at, kind }), 0)
        };
        let mut seen = Seen::default();
        seen.native(FIRST, budget(1), wait);
        assert_eq!((seen.no_room, seen.native_refused), (1, 0));
        seen.native(FIRST, budget(2), wait);
        assert_eq!((seen.no_room, seen.native_refused), (1, 1));
        seen.native(FIRST, budget(2), decline(FIRST));
        assert_eq!((seen.native_declined, seen.native_refused), (1, 1));
        seen.native(FIRST, budget(2), decline(SECOND));
        assert_eq!((seen.native_declined, seen.native_refused), (1, 2));
    }

    /// A sweep reads these files, and must not take a void run for a result.
    #[test]
    fn a_void_run_leaves_its_record_and_trace_empty() {
        let written = |gaps: &[String]| {
            let [mut trace, record] = ["trace", "record"].map(|name| {
                let name = format!("fn64-turn-check-{name}-{}", std::process::id());
                let path = std::env::temp_dir().join(name);
                let mut options = std::fs::OpenOptions::new();
                let options = options.write(true).create(true).truncate(true);
                let file = options.open(&path).unwrap();
                std::fs::remove_file(path).unwrap();
                file
            });
            std::io::Write::write_all(&mut trace, b"pump=1").unwrap();
            let files = [&trace, &record].map(|file| file.try_clone().unwrap());
            let mut out = record;
            let finished = Finished {
                trace: Some(trace),
                write: Box::new(move || {
                    std::io::Write::write_all(&mut out, b"{\"outcome\":\"completed\"}").unwrap()
                }),
            };
            let run = std::panic::AssertUnwindSafe(|| finished.unless(gaps).write());
            let ended = std::panic::catch_unwind(run).is_ok();
            (ended, files.map(|file| file.metadata().unwrap().len() > 0))
        };
        assert_eq!(written(&[]), (true, [true, true]));
        // This is also how a run ends that was skipped before its first turn.
        let gaps = Seen::default().gaps(&CpuRunCounts::default(), 0, 0);
        assert_eq!(written(&gaps), (false, [false, false]));
    }

    /// No other package may turn the taps on.
    #[test]
    fn only_this_probe_names_the_feature() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut named = Vec::new();
        for group in ["crates", "tools", "examples", "probes"] {
            for package in std::fs::read_dir(root.join(group)).unwrap() {
                let manifest = package.unwrap().path().join("Cargo.toml");
                let text = std::fs::read_to_string(&manifest).unwrap_or_default();
                if text.contains("turn-check") {
                    let package = manifest.parent().unwrap().file_name().unwrap();
                    named.push(package.to_str().unwrap().to_owned());
                }
            }
        }
        named.sort();
        assert_eq!(named, ["fn64-abi", "k10-probe"]);
        let shell = root.join("crates/fn64-shell/play/Cargo.toml");
        assert!(!std::fs::read_to_string(shell)
            .unwrap()
            .contains("turn-check"));
    }
}
