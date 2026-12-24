//! Counts every native and dynamic turn of a field run, and voids the run if
//! the runtime counted a turn that no tap saw (#1122).
//!
//! Two counters of the runtime are the reference. [`measure_cpu_run`] counts
//! native turns that retired something or were declined. The dispatch census
//! counts the turns of both lanes, which covers the native turns that were
//! refused.

use fn64_abi::recompiled::{
    dispatch_census_turns, set_dynamic_turn_observer, DynamicTurnEnd, DynamicTurnObserver,
    DynamicTurnStart,
};
use fn64_cpu_runtime::{
    measure_cpu_run, BlockExit, BlockRun, CpuFault, CpuFaultKind, CpuRunCounts,
    DynamicMappedErrorV1, ExecutionKey, GeneratedBankFn, InstructionBudget, Rdram, RecompContext,
};
use std::cell::RefCell;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Seen {
    /// Native turns that retired at least one instruction.
    native_ran: u64,
    /// Entries that no native turn starts at.
    native_declined: u64,
    /// Native turns that retired nothing for another reason.
    native_refused: u64,
    dynamic: u64,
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
        let count = match end {
            Err(_) => &mut self.dynamic_unfetched,
            Ok(DynamicTurnEnd { entry, run })
                if budget.is_some_and(|budget| has_no_room(entry, budget, run)) =>
            {
                &mut self.no_room
            }
            Ok(_) => &mut self.dynamic,
        };
        *count += 1;
    }

    /// What the taps and the runtime disagree about.
    fn gaps(&self, runtime: &CpuRunCounts, turns: u64) -> Vec<String> {
        let native_ran = runtime.verified_aot_entries + runtime.unidentified_runner_entries;
        let both = self.native_ran + self.native_declined + self.native_refused + self.dynamic;
        let mut gaps: Vec<_> = [
            ("native turns that ran", self.native_ran, native_ran),
            (
                "native turns declined",
                self.native_declined,
                runtime.declined_turns,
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
    SEEN.with_borrow_mut(|seen| seen.enter(entry));
    let run = runner(entry, budget, ctx, mem);
    SEEN.with_borrow_mut(|seen| seen.native(entry, budget, run));
    run
}

fn dynamic_enter(start: DynamicTurnStart, _: &RecompContext, _: &Rdram<'_>) {
    SEEN.with_borrow_mut(|seen| {
        seen.enter(start.attempted);
        seen.dynamic_budget = Some(start.budget);
    });
}

fn dynamic_leave(
    end: Result<DynamicTurnEnd, &DynamicMappedErrorV1>,
    _: &RecompContext,
    _: &Rdram<'_>,
) {
    SEEN.with_borrow_mut(|seen| seen.dynamic(end));
}

/// Run `probe` with both taps in place. Panics, so that the process fails, if a
/// turn went past them.
pub(crate) fn run(probe: impl FnOnce()) {
    let census = || dispatch_census_turns().expect("a turn-check run needs FN64_DISPATCH_CENSUS=1");
    census();
    SEEN.take();
    set_dynamic_turn_observer(Some(DynamicTurnObserver {
        enter: dynamic_enter,
        leave: dynamic_leave,
    }));
    let ((), receipt) = measure_cpu_run(probe);
    set_dynamic_turn_observer(None);
    let seen = SEEN.take();
    println!(
        "[turn-check] {seen:?} runtime={:?} census={}",
        receipt.counts(),
        census()
    );
    let gaps = seen.gaps(receipt.counts(), census());
    assert!(gaps.is_empty(), "turn-check: this run is void: {gaps:?}");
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
        let gaps = seen.gaps(receipt.counts(), u64::from(run.blocks));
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
            // The runtime counts none of these.
            dynamic_unfetched: 7,
            no_room: 6,
            ..Seen::default()
        };
        let runtime = CpuRunCounts {
            verified_aot_entries: 5,
            declined_turns: 4,
            ..CpuRunCounts::default()
        };
        assert_eq!(whole.gaps(&runtime, 14), Vec::<String>::new());
        let missed: [fn(&mut Seen); 5] = [
            |seen| seen.native_ran -= 1,
            |seen| seen.native_declined -= 1,
            |seen| seen.native_refused -= 1,
            |seen| seen.dynamic -= 1,
            |seen| seen.nested += 1,
        ];
        for change in missed {
            let mut seen = whole.clone();
            change(&mut seen);
            assert!(!seen.gaps(&runtime, 14).is_empty(), "{seen:?}");
        }
        let empty = Seen::default().gaps(&CpuRunCounts::default(), 0);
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
