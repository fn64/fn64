//! #1096. An extra slice end with nothing due must change no guest-visible
//! state. Compare issue observations at the same instruction, never by slice.
use super::*;
use fn64_clock_fixtures as code;
use fn64_cpu_runtime::{cpi, take_mmio_stall_cycles, GeneratedBankFn};

const PC: u32 = 0x8000_2000;
const SIZE: usize = 0x10000;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Lane {
    Dynamic,
    Resident,
    Sparse,
    Fixed,
}

const LANES: [Lane; 3] = [Lane::Dynamic, Lane::Resident, Lane::Fixed];

const DEPENDENCY_LANES: [Lane; 4] = [Lane::Dynamic, Lane::Resident, Lane::Sparse, Lane::Fixed];

pub(super) struct ClockGuard(Option<cpi::TransferPolicy>);

impl ClockGuard {
    pub(super) fn capture() -> Self {
        Self(cpi::transfer_policy())
    }
}

impl Drop for ClockGuard {
    fn drop(&mut self) {
        cpi::set_issue_timing(self.0);
    }
}

struct Machine {
    _clock: ClockGuard,
    lane: Lane,
    live: CanonicalLiveBlockProgramV1,
    cpu: RsContext,
    ram: Vec<u8>,
    index: u32,
    cycles: u32,
    start: u32,
}

impl Machine {
    fn slip(lane: Lane) -> Self {
        let run = if lane == Lane::Sparse {
            code::slip_sparse
        } else {
            code::slip
        };
        Self::new(lane, code::SLIP, run, code::slip_fixed)
    }

    fn new(lane: Lane, words: &[u32], resident: GeneratedBankFn, fixed: GeneratedBankFn) -> Self {
        let clock = ClockGuard::capture();
        with_host(|host| *host = crate::HostState::default());
        with_executor(|e| {
            *e = fn64_runtime::Executor::new();
            e.restore_cp0_clock(0, 0x1000, false);
        });
        cpi::reset_icache();
        take_mmio_stall_cycles();
        let entry = ExecutionKey::new(INSTALL_BANK, GuestPc::new(PC));
        let program = if lane == Lane::Dynamic {
            install_test_program(INSTALL_BANK, 0xd1)
        } else {
            let mut p = BlockProgram::new();
            let runner = if lane != Lane::Fixed { resident } else { fixed };
            p.register(
                CodeBank::new(INSTALL_BANK, entry.pc, words.to_vec()).unwrap(),
                GeneratedBankRunner::new_with_artifact_identity(
                    INSTALL_BANK,
                    runner,
                    ProgramArtifactIdentity::new([0xd1; 32]),
                ),
            )
            .unwrap();
            CatalogBlockProgramV1::new(p, entry, InstructionBudget::new(128).unwrap()).unwrap()
        };
        let live = set_catalog_block_program(
            CatalogResolverInstallV1::new(
                program,
                HostFunctionCatalogV1::new(Vec::new()).unwrap(),
                ProgramArtifactIdentity::new([0xd2; 32]),
            ),
            SIZE,
        );
        live.enable_dynamic_mapped_execution();
        let mut ram = vec![0; SIZE];
        for (i, &word) in words.iter().enumerate() {
            put_physical_word(&mut ram, 0x2000 + 4 * i as u32, word);
        }
        let mut cpu = RsContext::new();
        cpu.set_r(29, 0xffff_ffff_8000_4000);
        Self {
            _clock: clock,
            lane,
            live,
            cpu,
            ram,
            index: 0,
            cycles: 0,
            start: 0,
        }
    }

    fn warm(&self, len: u32) {
        warm_icache(
            &(0..len)
                .map(|i| GuestPc::new(PC + 4 * i))
                .collect::<Vec<_>>(),
        );
    }

    fn slice(&mut self, allowance: u32) -> (u32, u32, u32) {
        let mut mem = Rdram::new(&mut self.ram);
        let pc = GuestPc::new(PC + 4 * self.index);
        with_executor(|e| {
            self.cpu
                .synchronize_cop0_timing(e.cp0_count(), e.cp0_count_phase(), e.cp0_compare())
        });
        let target =
            resolve_unified_catalog_target(&self.live, INSTALL_BANK, pc, &mut self.cpu, &mut mem)
                .unwrap();
        assert_eq!(
            matches!(target, UnifiedCatalogTargetV1::Dynamic { .. }),
            self.lane == Lane::Dynamic
        );
        let run = if cpi::issue_timing() && self.lane != Lane::Dynamic {
            native_spans(&self.live, pc, allowance, &mut self.cpu, &mut mem)
        } else {
            dispatch_unified_catalog_slice(
                &self.live,
                target,
                InstructionBudget::new(allowance).unwrap(),
                &mut self.cpu,
                &mut mem,
            )
            .unwrap()
        };
        assert_ne!(run.instructions, 0);
        self.index += run.instructions;
        assert!(
            matches!(run.exit, BlockExit::Checkpoint(at) if at.pc.get() == PC + 4 * self.index),
            "{run:?}"
        );
        let stalls = take_mmio_stall_cycles();
        let elapsed = run.instructions + stalls;
        self.cycles += elapsed;
        with_executor(|e| {
            e.advance_clock_to(e.sim_time() + u64::from(elapsed));
            assert!(!e.cp0_timer_pending());
        });
        assert_eq!(self.cpu.cop0_random(), 31 - (self.index - self.start) % 32);
        (run.instructions, stalls, run.blocks)
    }
}

/// Native code of the issue clock runs only in spans. Up to `allowance` cycles
/// of them, with room to spare. A word that a span leaves to the stepper runs
/// in a dynamic block here, because no thread is booted.
fn native_spans(
    live: &CanonicalLiveBlockProgramV1,
    pc: GuestPc,
    allowance: u32,
    cpu: &mut RsContext,
    mem: &mut Rdram<'_>,
) -> fn64_cpu_runtime::DispatchRun {
    let mut at = ExecutionKey::new(INSTALL_BANK, pc);
    let mut total = fn64_cpu_runtime::DispatchRun {
        exit: BlockExit::Checkpoint(at),
        instructions: 0,
        blocks: 0,
    };
    let stalls = fn64_cpu_runtime::mmio_stall_cycles();
    loop {
        let spent = total.instructions + fn64_cpu_runtime::mmio_stall_cycles() - stalls;
        let Some(budget) = InstructionBudget::new(allowance.saturating_sub(spent)) else {
            return total;
        };
        let target = resolve_unified_catalog_target(live, at.bank, at.pc, cpu, mem).unwrap();
        let mut run = fn64_cpu_runtime::with_mmio_turn(total.instructions, || {
            fn64_cpu_runtime::span::sampled(cpu.cop0_status, || {
                dispatch_unified_catalog_slice_within(
                    live,
                    target,
                    budget,
                    Some(u32::MAX),
                    cpu,
                    mem,
                )
            })
        })
        .unwrap();
        if run.instructions == 0 {
            let unit =
                if fn64_cpu_runtime::decode(mem.load_w(at.pc.get() as i32 as i64 as u64) as u32)
                    .has_delay_slot()
                {
                    2
                } else {
                    1
                };
            if budget.get() < unit {
                return total;
            }
            let stepped = fn64_cpu_runtime::with_mmio_turn(total.instructions, || {
                run_dynamically(at, unit, cpu, mem)
            });
            run.instructions = stepped.instructions;
            run.blocks = 1;
            run.exit = match stepped.exit {
                BlockExit::ResolveTransfer { source_bank, target_pc } => {
                    BlockExit::Checkpoint(ExecutionKey::new(source_bank, target_pc))
                }
                exit => exit,
            };
        }
        total.instructions += run.instructions;
        total.blocks += run.blocks;
        total.exit = run.exit;
        let BlockExit::Checkpoint(next) = run.exit else {
            return total;
        };
        at = next;
    }
}

fn run_dynamically(
    at: ExecutionKey,
    budget: u32,
    cpu: &mut RsContext,
    mem: &mut Rdram<'_>,
) -> BlockRun {
    fn64_cpu_runtime::DynamicMappedUnitCatalogV1::new_linked()
        .activate_and_run_basic_block_view(
            at,
            InstructionBudget::new(budget).unwrap(),
            cpu,
            mem,
            |_| false,
            |_| false,
        )
        .unwrap()
        .run
}

// Scalar oracle for the synthetic instruction subset. Keep a delayed load
// across checkpoints. The negative control drops it at the recorded cuts.
fn slip_cycles(cuts: &[u32], carry: bool) -> u32 {
    let mut elapsed = 0;
    let mut load = None;
    for (index, &word) in code::SLIP[..55].iter().enumerate() {
        if !carry && cuts.contains(&(index as u32)) {
            load = None;
        }
        let rs = (word >> 21) & 31;
        let rt = (word >> 16) & 31;
        if load == Some(rs) || load == Some(rt) {
            elapsed += 1;
        }
        elapsed += 1;
        load = match word >> 26 {
            35 | 55 => Some(rt),
            0 | 4 | 16 => None,
            op => panic!("unknown synthetic opcode {op}"),
        };
    }
    elapsed
}

#[test]
fn m5_status_cut_moves_a_checkpoint_into_ld_mthi_or_lw_mtc0_epc() {
    // 49 and 51 reproduce the two observed partitions. The intervening
    // allowances reverse the error. Earlier neutral cuts are controls.
    for budget in [49, 51, 50, 52, 19, 25, 32, 35] {
        for lane in DEPENDENCY_LANES {
            let mut m = Machine::slip(lane);
            m.warm(55);
            let first = m.slice(budget);
            // Enough cycles to finish. A one-cycle surplus cannot admit the
            // guard pair. Neither lane gets told where to stop within a turn.
            let second = m.slice(60 - m.cycles);
            assert_eq!(m.index, 55);
            let expected = slip_cycles(&[first.0], true);
            assert_eq!(expected, 60);
            let resident = matches!(lane, Lane::Resident | Lane::Sparse);
            let prefix = budget - u32::from(!resident);
            let lost = matches!(prefix, 49 | 51);
            let stalls = match prefix {
                ..=47 => 1,
                48 | 49 => 2,
                50 | 51 => 3,
                _ => 4,
            };
            assert_eq!(
                first,
                (prefix, stalls, if resident { 1 } else { 2 }),
                "{lane:?}"
            );
            assert_eq!(
                second,
                (
                    55 - prefix,
                    5 - stalls - u32::from(lost),
                    if resident { 1 } else { 2 }
                ),
                "{lane:?}"
            );
            assert_eq!(m.cycles, slip_cycles(&[prefix], false));
            assert_eq!(m.cycles, if lost { 59 } else { expected });
            assert_eq!(with_executor(|e| e.cp0_count()), if lost { 29 } else { 30 });
        }
    }
}

#[test]
fn m5_without_the_pre_status_stall_all_lanes_split_the_same_dependency() {
    for prefix in [49, 51] {
        for lane in DEPENDENCY_LANES {
            let mut m = Machine::slip(lane);
            m.warm(55);
            // Start immediately after the first producer and consumer.
            m.start = 4;
            m.index = 4;
            let first = m.slice(prefix - 4);
            assert_eq!(m.index, prefix, "{lane:?}");
            assert_eq!(
                first.2,
                if matches!(lane, Lane::Resident | Lane::Sparse) {
                    1
                } else {
                    2
                }
            );
            m.slice(55 - m.cycles);
            assert_eq!((m.index, m.cycles), (55, 54));
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Issue {
    pc: u32,
    count: u32,
}

fn observations(lane: Lane, split: bool, revision: fn64_runtime::TimingRevision) -> Vec<Issue> {
    let mut m = Machine::new(lane, code::PROBES, code::probes, code::probes_fixed);
    super::super::execution::select_clock(revision);
    with_executor(|e| e.advance_clock_to(1));
    m.warm(25);
    if split {
        m.slice(1);
    }
    m.slice(25 - m.index);
    assert_eq!(m.cycles, 25);
    (1..=24)
        .map(|i| Issue {
            pc: PC + i * 4,
            count: m.cpu.r_u32(i as u8),
        })
        .collect()
}

#[test]
fn m1_extra_slice_exposes_missing_interior_offset() {
    let expected: Vec<_> = (1..=24)
        .map(|i| Issue {
            pc: PC + i * 4,
            count: (1 + i) / 2,
        })
        .collect();
    for lane in LANES {
        for split in [true, false] {
            let mut legacy = expected.clone();
            if !split && lane != Lane::Resident {
                // The EPC turn retired one word that the next block omits.
                for (i, issue) in legacy.iter_mut().enumerate() {
                    issue.count = (i as u32 + 1) / 2;
                }
                assert_eq!(legacy[0].count, 0);
                assert_eq!(expected[0].count, 1);
            }
            use fn64_runtime::TimingRevision::{Block, Issue as IssueClock};
            assert_eq!(
                observations(lane, split, Block),
                legacy,
                "{lane:?} split={split}"
            );
            assert_eq!(
                observations(lane, split, IssueClock),
                expected,
                "{lane:?} split={split}"
            );
        }
    }
}

#[test]
fn index_63_misses_all_eight_refills_at_issue() {
    let mut words = [0; 64];
    words[63] = 0x4008_4800;
    for hot in [true, false] {
        let mut m = Machine::new(Lane::Dynamic, &words, code::slip, code::slip_fixed);
        if hot {
            m.warm(64);
        }
        m.slice(64);
        assert_eq!(m.cycles, if hot { 64 } else { 456 });
        let ideal = if hot { 31 } else { 227 };
        assert_eq!(m.cpu.r_u32(8), 31);
        assert_eq!(ideal - m.cpu.r_u32(8), if hot { 0 } else { 196 });
    }
}

// Each word in a generated subprogram reads Count to a fresh register.
// Observing the entire stream at the end adds no instrumentation cuts.
#[test]
fn hot_count_streams_are_invariant_under_independent_allowances_and_extra_ends() {
    fn draw(seed: &mut u32, range: u32) -> u32 {
        *seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        (*seed >> 8) % range
    }
    let mut seed = 1096;
    for case in 0..64 {
        let start = 1 + draw(&mut seed, 12);
        let end = start + 1 + draw(&mut seed, 25 - start);
        let phase = draw(&mut seed, 2);
        let base = u32::MAX - draw(&mut seed, 16);
        let oracle: Vec<_> = (start..end)
            .map(|i| Issue {
                pc: PC + i * 4,
                count: base.wrapping_add((phase + i - start) / 2),
            })
            .collect();
        use fn64_runtime::TimingRevision;
        for (lane, revision) in LANES
            .into_iter()
            .flat_map(|lane| [TimingRevision::Block, TimingRevision::Issue].map(|r| (lane, r)))
        {
            let mut m = Machine::new(lane, code::PROBES, code::probes, code::probes_fixed);
            super::super::execution::select_clock(revision);
            m.start = start;
            m.index = start;
            m.warm(end);
            let tags = cpi::icache_tags();
            with_executor(|e| {
                e.set_cp0_count(base);
                e.advance_clock_to(u64::from(phase));
            });
            let mut schedule = Vec::new();
            while m.index < end {
                let allowance = 1 + draw(&mut seed, 11);
                let cut = if draw(&mut seed, 3) == 0 {
                    1 + draw(&mut seed, allowance)
                } else {
                    allowance
                };
                let limit = cut.min(end - m.index);
                schedule.push(limit);
                m.slice(limit);
            }
            let observed: Vec<_> = (start..end)
                .map(|i| Issue {
                    pc: PC + i * 4,
                    count: m.cpu.r_u32(i as u8),
                })
                .collect();
            assert_eq!(observed, oracle, "case {case} {lane:?} cuts {schedule:?}");
            assert_eq!(m.cycles, end - start);
            assert_eq!(cpi::icache_tags(), tags);
        }
    }
}

#[test]
fn cache_invalidates_a_separate_warm_line() {
    use fn64_runtime::TimingRevision::{Block, Issue};
    for revision in [Block, Issue] {
        for (lane, runner) in [
            (Lane::Dynamic, code::invalidate as GeneratedBankFn),
            (Lane::Fixed, code::invalidate),
            (Lane::Resident, code::invalidate),
            (Lane::Resident, code::invalidate_sparse),
        ] {
            let mut m = Machine::new(lane, code::INVALIDATE, runner, code::invalidate_fixed);
            super::super::execution::select_clock(revision);
            m.warm(1);
            let victim = 0x8000_4000;
            warm_icache(&[GuestPc::new(victim)]);
            assert_eq!(cpi::block_fetch_cost(victim, 0x4000, 1), 0);
            assert_eq!(m.slice(1), (1, 0, 1));
            let expected = if revision == Block && lane == Lane::Resident {
                0
            } else {
                49
            };
            assert_eq!(
                cpi::block_fetch_cost(victim, 0x4000, 1),
                expected,
                "{revision:?} {lane:?}"
            );
            assert_eq!(cpi::block_fetch_cost(PC, 0x2000, 1), 0);
        }
    }
}

#[test]
fn cache_in_a_slot_only_invalidates_when_executed() {
    use fn64_runtime::TimingRevision::{Block, Issue};
    for revision in [Block, Issue] {
        for (lane, runner) in [
            (Lane::Dynamic, code::slots as GeneratedBankFn),
            (Lane::Resident, code::slots),
            (Lane::Resident, code::slots_sparse),
        ] {
            let mut m = Machine::new(lane, code::SLOTS, runner, runner);
            super::super::execution::select_clock(revision);
            m.warm(6);
            let victim = 0x8000_4000;
            warm_icache(&[GuestPc::new(victim)]);
            m.slice(2);
            assert_eq!(
                cpi::predecessor(),
                (revision == Issue).then_some(code::SLOTS[1])
            );
            let expected = if revision == Block && lane == Lane::Resident {
                0
            } else {
                49
            };
            assert_eq!(
                cpi::block_fetch_cost(victim, 0x4000, 1),
                expected,
                "{revision:?} {lane:?}"
            );
            m.slice(2);
            assert_eq!(
                cpi::predecessor(),
                (revision == Issue).then_some(code::SLOTS[2])
            );
            assert_eq!(cpi::block_fetch_cost(victim, 0x4000, 1), 0);
        }
    }
}

#[test]
fn m5_retains_each_dependency_across_cuts_and_reversals() {
    for policy in [cpi::TransferPolicy::Carry, cpi::TransferPolicy::Clear] {
        for lane in DEPENDENCY_LANES {
            for budget in [19, 25, 32, 35, 48, 49, 50, 51, 52, 53] {
                let mut m = Machine::slip(lane);
                cpi::set_issue_timing(Some(policy));
                m.warm(55);
                let first = m.slice(budget);
                m.slice(60 - m.cycles);
                assert_eq!(
                    (m.index, m.cycles),
                    (55, 60),
                    "{lane:?} {policy:?} {budget}"
                );
                assert_eq!(m.cycles, slip_cycles(&[first.0], true));
                assert_eq!(with_executor(|e| e.cp0_count()), 30);
            }
            for prefix in [49, 51] {
                let mut m = Machine::slip(lane);
                cpi::set_issue_timing(Some(policy));
                m.warm(55);
                m.start = 4;
                m.index = 4;
                m.slice(prefix - 4);
                assert_eq!(m.index, prefix);
                m.slice(55 - m.cycles);
                assert_eq!((m.index, m.cycles), (55, 55));
            }
        }
    }
}

#[test]
fn transfer_policy_changes_only_the_slot_to_target_dependency() {
    use cpi::TransferPolicy::{Carry, Clear};
    for lane in DEPENDENCY_LANES {
        for policy in [Carry, Clear] {
            let mut m = Machine::new(
                lane,
                code::PAIR,
                if lane == Lane::Sparse {
                    code::pair_sparse
                } else {
                    code::pair
                },
                code::pair_fixed,
            );
            cpi::set_issue_timing(Some(policy));
            m.warm(3);
            m.slice(2);
            assert_eq!((m.index, m.cycles), (2, 2));
            assert_eq!(
                cpi::predecessor(),
                (policy == Carry).then_some(code::PAIR[1])
            );
            m.slice(1);
            assert_eq!(
                (m.index, m.cycles),
                (3, if policy == Carry { 4 } else { 3 })
            );
            assert_eq!(cpi::predecessor(), Some(code::PAIR[2]));
        }
    }
}

#[test]
fn lane_changes_keep_a_load_interlock_on_the_same_cpu() {
    for source in DEPENDENCY_LANES {
        for destination in DEPENDENCY_LANES {
            let next = Machine::slip(destination);
            let mut m = Machine::slip(source);
            super::super::execution::select_clock(fn64_runtime::TimingRevision::Issue);
            m.warm(4);
            m.slice(3);
            assert_eq!(cpi::predecessor(), Some(code::SLIP[2]));
            m.live = next.live;
            m.lane = destination;
            m.slice(1);
            assert_eq!(m.cycles, 5, "{source:?} to {destination:?}");
            assert_eq!(cpi::predecessor(), Some(code::SLIP[3]));
        }
    }
}

#[test]
fn flushes_at_architectural_entries_return_reset_and_opaque_calls() {
    let mut m = Machine::new(Lane::Dynamic, code::SLIP, code::slip, code::slip_fixed);
    super::super::execution::select_clock(fn64_runtime::TimingRevision::Issue);
    let at = ExecutionKey::new(INSTALL_BANK, GuestPc::new(PC));
    let load = code::SLIP[2];
    cpi::retire_straight(load);
    assert_eq!(
        fn64_cpu_runtime::enter_pending_interrupt(&mut m.cpu, at.pc),
        None
    );
    assert_eq!(cpi::predecessor(), Some(load));
    m.cpu.cop0_status = 0x8001;
    m.cpu.cop0_cause = 0x8000;
    assert!(fn64_cpu_runtime::enter_pending_interrupt(&mut m.cpu, at.pc).is_some());
    assert_eq!(cpi::predecessor(), None);
    cpi::retire_straight(load);
    assert_eq!(m.cpu.exception_return_pc(), PC);
    assert_eq!(cpi::predecessor(), None);
    cpi::retire_straight(load);
    let fault = fn64_cpu_runtime::CpuFault::instruction_address_error(at);
    assert!(fault.enter_exception(&mut m.cpu).is_some());
    assert_eq!(cpi::predecessor(), None);
    cpi::retire_straight(load);
    cpi::reset_icache();
    assert_eq!(cpi::predecessor(), None);
    cpi::retire_straight(load);
    let enabled = BLOCK_HOST_BOUNDARY_HISTORY_ENABLED.replace(false);
    invoke_observed_block_host(
        at.pc,
        at,
        |_, _| {
            assert_eq!(cpi::predecessor(), None);
            cpi::retire_straight(code::SLIP[2]);
        },
        &mut m.cpu,
        &mut Rdram::new(&mut m.ram),
    );
    BLOCK_HOST_BOUNDARY_HISTORY_ENABLED.set(enabled);
    assert_eq!(cpi::predecessor(), None);
}

#[test]
fn restoring_tags_drops_the_abandoned_load() {
    let mut m = Machine::new(Lane::Dynamic, code::SLIP, code::slip, code::slip_fixed);
    cpi::set_issue_timing(Some(cpi::TransferPolicy::Carry));
    m.warm(4);
    let saved = cpi::icache_tags();
    m.slice(3);
    assert_eq!(cpi::predecessor(), Some(code::SLIP[2]));
    cpi::restore_icache_tags(&saved);
    assert_eq!(cpi::predecessor(), None);
    assert_eq!(m.slice(1), (1, 0, 1));
    assert_eq!(m.cycles, 4);
}

#[test]
fn nested_oracle_install_restores_the_previous_clock() {
    let _outer = Machine::new(Lane::Dynamic, code::SLIP, code::slip, code::slip_fixed);
    cpi::set_issue_timing(Some(cpi::TransferPolicy::Clear));
    {
        let _inner = Machine::new(Lane::Dynamic, code::SLIP, code::slip, code::slip_fixed);
        cpi::set_issue_timing(Some(cpi::TransferPolicy::Carry));
    }
    assert!(cpi::issue_timing());
    cpi::retire_transfer(0);
    assert_eq!(cpi::predecessor(), None);
}

#[test]
fn a_native_turn_publishes_its_last_word_to_the_next_one() {
    use fn64_cpu_runtime::set_mmio_hooks;
    thread_local! { static SEEN: Cell<Option<u32>> = const { Cell::new(None) }; }
    fn read(_: u64) -> Option<u32> {
        SEEN.set(cpi::predecessor());
        Some(17)
    }
    for lane in [Lane::Resident, Lane::Sparse, Lane::Fixed] {
        let mut m = Machine::slip(lane);
        cpi::set_issue_timing(Some(cpi::TransferPolicy::Carry));
        let old = set_mmio_hooks(Some(read), None);
        cpi::retire_straight(code::SLIP[3]);
        m.cpu.set_r32(29, 0xa460_0010u32 as i32);
        m.warm(3);
        m.slice(3);
        let last = cpi::predecessor();
        set_mmio_hooks(old.0, old.1);
        assert_eq!(m.cpu.r_u32(8), 17);
        assert_eq!(SEEN.take(), Some(code::SLIP[1]), "{lane:?}");
        assert_eq!(last, Some(code::SLIP[2]));
    }
}

#[test]
fn refused_native_pair_keeps_the_interlock_for_retry() {
    for run in [
        code::slip as GeneratedBankFn,
        code::slip_sparse,
        code::slip_fixed,
    ] {
        let mut m = Machine::slip(Lane::Resident);
        cpi::set_issue_timing(Some(cpi::TransferPolicy::Carry));
        cpi::retire_straight(code::SLIP[52]);
        m.warm(55);
        let refused = run_attempt(&mut m, run, 53, 1);
        assert_eq!(refused.instructions, 0);
        assert_eq!(take_mmio_stall_cycles(), 0);
        assert_eq!(cpi::predecessor(), Some(code::SLIP[52]));
        let retried = run_attempt(&mut m, run, 53, 2);
        assert_eq!(retried.instructions, 2);
        assert_eq!(take_mmio_stall_cycles(), 1);
        assert_eq!(cpi::predecessor(), Some(0));
    }
}

#[test]
fn dmfc0_count_includes_the_multiply_stall_only_at_issue() {
    use fn64_runtime::TimingRevision::{Block, Issue};
    for (clock, expected) in [(Block, 1), (Issue, 3)] {
        for lane in DEPENDENCY_LANES {
            let runner = if lane == Lane::Sparse {
                code::wide_count_sparse
            } else {
                code::wide_count
            };
            let mut m = Machine::new(lane, code::WIDE_COUNT, runner, code::wide_count_fixed);
            super::super::execution::select_clock(clock);
            m.warm(3);
            m.slice(3);
            // MULT and NOP precede Count. Only issue includes the four
            // multiply stalls in the interior sample. Both pay them at exit.
            assert_eq!(m.cpu.r(8), expected, "{clock:?} {lane:?}");
            assert_eq!(m.cycles, 7, "{clock:?} {lane:?}");
        }
    }
}

#[test]
fn a_count_read_in_a_slot_sees_the_branch_and_the_multiply_stall() {
    for (lane, runner) in [
        (Lane::Dynamic, code::slot_count as GeneratedBankFn),
        (Lane::Resident, code::slot_count),
        (Lane::Resident, code::slot_count_sparse),
    ] {
        let mut m = Machine::new(lane, code::SLOT_COUNT, runner, runner);
        super::super::execution::select_clock(fn64_runtime::TimingRevision::Issue);
        m.warm(4);
        with_executor(|e| e.advance_clock_to(1));
        m.slice(4);
        assert_eq!(m.cycles, 8);
        assert_eq!(m.cpu.r_u32(8), 4, "{lane:?}");
    }
}

#[test]
fn bus_samples_precede_their_own_stall_and_include_prior_interlocks() {
    use fn64_cpu_runtime::{charge_mmio_stall_cycles, mmio_elapsed_cycles, set_mmio_hooks};
    thread_local! { static SAMPLES: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) }; }
    fn read(_: u64) -> Option<u32> {
        SAMPLES.with(|samples| samples.borrow_mut().push(mmio_elapsed_cycles()));
        charge_mmio_stall_cycles(5);
        Some(17)
    }
    fn write(_: u64, _: u32) -> bool {
        SAMPLES.with(|samples| samples.borrow_mut().push(mmio_elapsed_cycles()));
        charge_mmio_stall_cycles(3);
        true
    }
    for lane in LANES {
        let mut m = Machine::new(lane, code::BUS, code::bus, code::bus_fixed);
        let old = set_mmio_hooks(Some(read), Some(write));
        super::super::execution::select_clock(fn64_runtime::TimingRevision::Issue);
        m.cpu.set_r32(4, 0xa460_0010u32 as i32);
        m.warm(6);
        // All the cycles of the six words, so that no lane stops before.
        m.slice(22);
        set_mmio_hooks(old.0, old.1);
        assert_eq!(SAMPLES.take(), [5, 10, 18], "{lane:?}");
        assert_eq!(m.cpu.r_u32(8), 17);
        assert_eq!(m.cpu.r_u32(9), 8);
        assert_eq!(m.cycles, 22);
    }
}

#[test]
fn at_index_63_count_includes_the_eight_refills() {
    for (lane, runner) in [
        (Lane::Dynamic, code::cold as GeneratedBankFn),
        (Lane::Resident, code::cold),
        (Lane::Resident, code::cold_sparse),
        (Lane::Fixed, code::cold),
    ] {
        for hot in [true, false] {
            let mut m = Machine::new(lane, code::COLD, runner, code::cold_fixed);
            super::super::execution::select_clock(fn64_runtime::TimingRevision::Issue);
            if hot {
                m.warm(64);
            }
            m.slice(64);
            assert_eq!(m.cycles, if hot { 64 } else { 456 });
            assert_eq!(m.cpu.r_u32(8), if hot { 31 } else { 227 }, "{lane:?}");
        }
    }
}

#[test]
fn self_invalidation_waits_for_the_next_issue_to_refill() {
    for lane in LANES {
        for split in [true, false] {
            let mut m = Machine::new(
                lane,
                code::INVALIDATE,
                code::invalidate,
                code::invalidate_fixed,
            );
            super::super::execution::select_clock(fn64_runtime::TimingRevision::Issue);
            m.cpu.set_r32(29, PC as i32);
            m.warm(2);
            let warm = cpi::icache_tags();
            if split {
                m.slice(1);
                assert_eq!(m.cycles, 1);
                assert_ne!(cpi::icache_tags(), warm);
            }
            m.slice(2 - m.index);
            assert_eq!(m.cycles, 51, "{lane:?} split={split}");
            assert_eq!(cpi::icache_tags(), warm);
        }
    }
}

#[test]
fn annulled_multiply_only_spends_fetch_and_base() {
    for (lane, runner) in [
        (Lane::Dynamic, code::annul as GeneratedBankFn),
        (Lane::Resident, code::annul),
        (Lane::Resident, code::annul_sparse),
        (Lane::Fixed, code::annul),
    ] {
        let mut m = Machine::new(lane, code::ANNUL, runner, code::annul_fixed);
        super::super::execution::select_clock(fn64_runtime::TimingRevision::Issue);
        m.index = 7;
        m.start = 7;
        m.warm(8);
        m.slice(2);
        assert_eq!(m.cycles, 51, "{lane:?}");
        assert_eq!(m.cpu.cop0_random(), 29);
        assert_eq!(cpi::predecessor(), Some(code::ANNUL[7]));
        assert_eq!(cpi::block_fetch_cost(PC + 32, 0x2020, 1), 0);
    }
}

#[test]
fn annulled_bltzall_writes_the_link_but_skips_multiply_latency_and_effects() {
    for (lane, runner) in [
        (Lane::Dynamic, code::link_annul as GeneratedBankFn),
        (Lane::Resident, code::link_annul),
        (Lane::Sparse, code::link_annul_sparse),
        (Lane::Fixed, code::link_annul_fixed),
    ] {
        let mut m = Machine::new(lane, code::LINK_ANNUL, runner, code::link_annul_fixed);
        cpi::set_issue_timing(Some(cpi::TransferPolicy::Carry));
        m.index = 7;
        m.start = 7;
        m.cpu.lo = 17;
        m.warm(8);
        m.slice(2);
        assert_eq!(m.cpu.r_u32(31), PC + 36);
        assert_eq!(m.cpu.lo, 17);
        assert_eq!(m.cpu.cop0_random(), 29);
        assert_eq!(m.cycles, 51, "{lane:?}");
        assert_eq!(cpi::predecessor(), Some(code::LINK_ANNUL[7]));
        assert_eq!(cpi::block_fetch_cost(PC + 32, 0x2020, 1), 0);
    }
}

#[test]
fn verified_entry_and_replaced_suffix_do_not_fetch_rejected_words() {
    // Without the live program's watch on its code, the turn itself has to see
    // that the words behind its store changed.
    for (refused, watched) in [(true, true), (false, true), (false, false)] {
        let mut m = Machine::new(
            Lane::Fixed,
            code::REPLACE,
            code::replace,
            code::replace_fixed,
        );
        super::super::execution::select_clock(fn64_runtime::TimingRevision::Issue);
        m.cpu.set_r32(4, PC as i32);
        put_physical_word(&mut m.ram, 0x4000, 0x2402_000b);
        if refused {
            put_physical_word(&mut m.ram, 0x2020, 1);
        }
        if !watched {
            fn64_cpu_runtime::set_guest_write_boundary_observer(None);
        }
        let run = run_attempt(&mut m, code::replace_fixed, 0, 11);
        assert_eq!(run.instructions, if refused { 0 } else { 2 });
        assert_eq!(take_mmio_stall_cycles(), if refused { 0 } else { 50 });
        assert_eq!(cpi::predecessor(), (!refused).then_some(code::REPLACE[1]));
        assert_eq!(cpi::block_fetch_cost(PC + 32, 0x2020, 1), 49);
    }
}

fn run_attempt(m: &mut Machine, runner: GeneratedBankFn, at: u32, budget: u32) -> BlockRun {
    run_at_pc(m, runner, PC + at * 4, budget)
}

fn run_at_pc(m: &mut Machine, runner: GeneratedBankFn, pc: u32, budget: u32) -> BlockRun {
    let entry = ExecutionKey::new(INSTALL_BANK, GuestPc::new(pc));
    let mut mem = Rdram::new(&mut m.ram);
    if m.lane == Lane::Dynamic {
        return run_dynamically(entry, budget, &mut m.cpu, &mut mem);
    }
    let room = cpi::issue_timing().then_some(u32::MAX);
    let budget = InstructionBudget::new(budget).unwrap();
    fn64_cpu_runtime::span::within(room, || runner(entry, budget, &mut m.cpu, &mut mem))
}

/// Whether a native turn ended before the word at `at`, for the stepper.
fn left_to_the_stepper(m: &Machine, run: &BlockRun, at: u32) -> bool {
    m.lane != Lane::Dynamic
        && cpi::issue_timing()
        && matches!(run.exit, BlockExit::Checkpoint(next) if next.pc.get() == at)
}

#[test]
fn disabled_cu1_branch_with_one_instruction_left() {
    use fn64_runtime::TimingRevision::{Block, Issue};
    for (lane, runner) in [
        (Lane::Dynamic, code::cu1 as GeneratedBankFn),
        (Lane::Resident, code::cu1),
        (Lane::Sparse, code::cu1_sparse),
        (Lane::Fixed, code::cu1_fixed),
    ] {
        for clock in [Block, Issue] {
            let mut m = Machine::new(lane, code::CU1, runner, code::cu1_fixed);
            super::super::execution::select_clock(clock);
            m.cpu.cop0_status &= !(1 << 29);
            let run = run_attempt(&mut m, runner, 0, 1);
            // Fixed turns reject CU1-disabled entries before entering the
            // runner. Dynamic execution checks the pair budget before CU1.
            let fault = clock == Block && matches!(lane, Lane::Resident | Lane::Sparse);
            assert_eq!(
                run.instructions,
                u32::from(fault),
                "{lane:?} {clock:?} {run:?}"
            );
            match run.exit {
                BlockExit::Fault(f) if lane == Lane::Fixed => {
                    assert_eq!(f.kind, CpuFaultKind::MissingAotEntry);
                    assert_eq!(f.at.pc.get(), PC);
                }
                BlockExit::Fault(f) if fault => {
                    assert_eq!(f.at.pc.get(), PC);
                    assert!(matches!(f.kind, CpuFaultKind::Exception {
                        exception: CpuException::CoprocessorUnusable,
                        coprocessor: Some(1), epc, branch_delay: false, ..
                    } if epc.get() == PC));
                }
                BlockExit::Checkpoint(at) if !fault && lane != Lane::Fixed => {
                    assert_eq!(at.pc.get(), PC)
                }
                _ => panic!("{lane:?} {clock:?} {run:?}"),
            }
            assert_eq!(take_mmio_stall_cycles(), if fault { 49 } else { 0 });
            assert_eq!(
                cpi::block_fetch_cost(PC, 0x2000, 1),
                if fault { 0 } else { 49 }
            );
        }
    }
}

#[test]
fn eret_does_not_republish_the_preceding_load_at_turn_exit() {
    for (lane, runner) in [
        (Lane::Dynamic, code::return_words as GeneratedBankFn),
        (Lane::Resident, code::return_words),
        (Lane::Sparse, code::return_words_sparse),
    ] {
        let mut m = Machine::new(lane, code::RETURN_WORDS, runner, runner);
        cpi::set_issue_timing(Some(cpi::TransferPolicy::Carry));
        cpi::retire_straight(code::SLIP[2]);
        m.cpu.cop0_status = 2;
        m.cpu.cop0_epc = GuestPc::new(PC + 64).sign_extended();
        m.warm(2);
        let run = run_attempt(&mut m, runner, 0, 2);
        if lane != Lane::Dynamic {
            assert!(left_to_the_stepper(&m, &run, PC + 4), "{lane:?} {run:?}");
            assert_eq!((run.instructions, m.cpu.cop0_random()), (1, 30));
            assert_eq!(m.cpu.cop0_status, 2);
            assert_eq!(take_mmio_stall_cycles(), 1);
            assert_eq!(cpi::predecessor(), Some(code::RETURN_WORDS[0]));
            continue;
        }
        assert!(
            matches!(run.exit, BlockExit::ResolveTransfer { target_pc, .. }
                if target_pc.get() == PC + 64),
            "{lane:?} {run:?}"
        );
        assert_eq!(run.instructions, 2);
        assert_eq!(m.cpu.cop0_status & 2, 0);
        assert_eq!(m.cpu.cop0_random(), 29);
        assert_eq!(take_mmio_stall_cycles(), 1); // Incoming LW to the same rt.
        assert_eq!(cpi::predecessor(), None, "{lane:?}");
    }
}

#[test]
fn uncached_count_sees_its_fetch_and_the_rejected_load_refunds_its_own() {
    for (lane, runner) in [
        (Lane::Dynamic, code::uncached as GeneratedBankFn),
        (Lane::Resident, code::uncached),
        (Lane::Sparse, code::uncached_sparse),
        (Lane::Fixed, code::uncached_fixed),
    ] {
        let mut m = Machine::new(lane, code::UNCACHED, runner, code::uncached_fixed);
        cpi::set_issue_timing(Some(cpi::TransferPolicy::Carry));
        m.cpu.set_r32(4, 0x8100_0000u32 as i32);
        m.cpu.synchronize_cop0_timing(0, 0, 100);
        let before = cpi::icache_tags();
        let run = run_at_pc(&mut m, runner, 0xa000_2000, 2);
        assert!(
            matches!(run.exit, BlockExit::Fault(f) if f.at.pc.get() == 0xa000_2004)
                || left_to_the_stepper(&m, &run, 0xa000_2004),
            "{lane:?} {run:?}"
        );
        assert_eq!(run.instructions, 1);
        assert_eq!(m.cpu.r_u32(8), 19);
        assert_eq!(take_mmio_stall_cycles(), 39);
        assert_eq!(cpi::icache_tags(), before);
        assert_eq!(cpi::predecessor(), Some(code::UNCACHED[0]));
    }
}

#[test]
fn a_failed_data_access_charges_only_the_attempted_prefix() {
    use fn64_runtime::TimingRevision::{Block, Issue};
    for (pair, words, dense, sparse, fixed) in [
        (
            false,
            code::BAD_LOAD,
            code::bad_load as GeneratedBankFn,
            code::bad_load_sparse as GeneratedBankFn,
            code::bad_load_fixed as GeneratedBankFn,
        ),
        (
            true,
            code::BAD_PAIR,
            code::bad_pair,
            code::bad_pair_sparse,
            code::bad_pair_fixed,
        ),
    ] {
        for (lane, runner) in [
            (Lane::Dynamic, dense),
            (Lane::Resident, dense),
            (Lane::Sparse, sparse),
            (Lane::Fixed, fixed),
        ] {
            for (clock, architectural) in [(Block, false), (Issue, false), (Issue, true)] {
                let mut m = Machine::new(lane, words, runner, fixed);
                super::super::execution::select_clock(clock);
                m.cpu.initialize_invalid_tlb_entries();
                m.cpu.set_r32(
                    4,
                    if architectural {
                        0x4000
                    } else {
                        0x8100_0000u32 as i32
                    },
                );
                // Displace a live tag, so rolling back to an empty line cannot pass.
                warm_icache(&[GuestPc::new(PC + 0x4020)]);
                let run = run_attempt(&mut m, runner, 7, 3);
                // Native code of the issue clock checks the access first.
                let refused = clock == Issue && lane != Lane::Dynamic;
                let architectural = architectural && !refused;
                match run.exit {
                    BlockExit::Fault(fault) if !refused => {
                        let raised = matches!(fault.kind, CpuFaultKind::Exception { .. });
                        assert_eq!(raised, architectural, "{fault:?}");
                        if architectural {
                            assert!(
                                matches!(fault.kind, CpuFaultKind::Exception { epc, branch_delay, .. } if epc.get() == PC + 32 && branch_delay == pair)
                            );
                        }
                    }
                    _ => assert!(left_to_the_stepper(&m, &run, PC + 32), "{lane:?} {run:?}"),
                }
                assert_eq!(
                    run.instructions,
                    if architectural {
                        2 + u32::from(pair)
                    } else {
                        1
                    }
                );
                // Block native retains the rejected unit's interlock. Only
                // issue timing rolls back to the completed prefix in every lane.
                let expected = match (clock, lane, architectural) {
                    (_, _, true) => 99,
                    (Block, Lane::Resident | Lane::Sparse | Lane::Fixed, false) => 50,
                    _ => 49,
                };
                assert_eq!(
                    take_mmio_stall_cycles(),
                    expected,
                    "{clock:?} {lane:?} pair={pair} architectural={architectural}"
                );
                assert_eq!(cpi::block_fetch_cost(PC, 0x2000, 1), 0);
                if !architectural {
                    assert_eq!(cpi::predecessor(), (clock == Issue).then_some(words[7]));
                    assert_eq!(cpi::block_fetch_cost(PC + 0x4020, 0x6020, 1), 0);
                }
                assert_eq!(
                    cpi::block_fetch_cost(PC + 32, 0x2020, 1),
                    if architectural { 0 } else { 49 }
                );
            }
        }
    }
}

#[test]
fn a_misaligned_jump_counts_the_fault_without_fetching_another_word() {
    for (lane, runner) in [
        (Lane::Dynamic, code::misaligned as GeneratedBankFn),
        (Lane::Resident, code::misaligned),
        (Lane::Sparse, code::misaligned_sparse),
        (Lane::Fixed, code::misaligned_fixed),
    ] {
        let mut m = Machine::new(lane, code::MISALIGNED, runner, code::misaligned_fixed);
        cpi::set_issue_timing(Some(cpi::TransferPolicy::Carry));
        m.cpu.set_r32(4, (PC + 33) as i32);
        let run = run_attempt(&mut m, runner, 6, 3);
        if lane != Lane::Dynamic {
            assert!(left_to_the_stepper(&m, &run, PC + 24), "{lane:?} {run:?}");
            assert_eq!((run.instructions, take_mmio_stall_cycles()), (0, 0));
            assert_eq!(cpi::block_fetch_cost(PC, 0x2000, 1), 49);
            continue;
        }
        assert_eq!(run.instructions, 3, "{lane:?} {run:?}");
        assert!(matches!(run.exit, BlockExit::Fault(f) if f.at.pc.get() == PC + 33));
        assert_eq!(take_mmio_stall_cycles(), 49);
        assert_eq!(cpi::block_fetch_cost(PC + 32, 0x2020, 1), 49);
    }
}

#[test]
fn a_jump_in_a_delay_slot_costs_its_target_the_same_in_all_lanes() {
    use fn64_runtime::TimingRevision::{Block, Issue};
    for (lane, runner) in [
        (Lane::Dynamic, code::chain as GeneratedBankFn),
        (Lane::Resident, code::chain),
        (Lane::Sparse, code::chain_sparse),
    ] {
        for (clock, taken) in [(Block, true), (Block, false), (Issue, true), (Issue, false)] {
            let mut m = Machine::new(lane, code::CHAIN, runner, runner);
            super::super::execution::select_clock(clock);
            m.cpu.set_r32(4, i32::from(!taken));
            let run = run_attempt(&mut m, runner, 5, 8);
            let at = format!("{lane:?} {clock:?} taken {taken}: {run:?}");
            if clock == Issue && lane != Lane::Dynamic {
                assert!(left_to_the_stepper(&m, &run, PC + 24), "{at}");
                assert_eq!((run.instructions, take_mmio_stall_cycles()), (1, 49));
                continue;
            }
            let next = match run.exit {
                BlockExit::Transfer(to) => to.pc,
                BlockExit::ResolveTransfer { target_pc, .. } => target_pc,
                _ => panic!("{at}"),
            };
            // The second branch counts from its slot, whose line is cold as well.
            assert_eq!(next.get(), PC + 4 * if taken { 19 } else { 11 }, "{at}");
            assert_eq!(run.instructions, 3, "{at}");
            assert_eq!(take_mmio_stall_cycles(), 49 + 50, "{at}");
            assert_eq!(m.cpu.r(8), if taken { 7 } else { 0 }, "{at}");
            assert_eq!(m.cpu.cop0_random(), 27, "{at}");
            let last = (clock == Issue).then_some(code::CHAIN[7]);
            assert_eq!(cpi::predecessor(), last, "{at}");
        }
    }
}

#[test]
fn a_refused_fixed_entry_preserves_the_preceding_turns() {
    let mut m = Machine::slip(Lane::Fixed);
    cpi::set_issue_timing(Some(cpi::TransferPolicy::Carry));
    for at in [0, 1, 2] {
        let run = run_attempt(&mut m, code::slip_fixed, at, 1);
        assert_eq!(run.instructions, 1);
    }
    let before = cpi::icache_tags();
    put_physical_word(&mut m.ram, 0x200c, 0);
    let run = run_attempt(&mut m, code::slip_fixed, 3, 8);
    assert_eq!(run.instructions, 0);
    assert!(matches!(run.exit, BlockExit::ImageChanged { .. }));
    assert_eq!(cpi::predecessor(), Some(code::SLIP[2]));
    assert_eq!(cpi::icache_tags(), before);
    assert_eq!(take_mmio_stall_cycles(), 49);
    assert_eq!(m.cpu.cop0_random(), 28);
}

#[test]
fn cache_hit_invalidate_uses_a_direct_operand_and_the_selected_fetch_order() {
    use fn64_runtime::TimingRevision::{Block, Issue};
    for revision in [Block, Issue] {
        for (lane, runner) in [
            (Lane::Dynamic, code::invalidate as GeneratedBankFn),
            (Lane::Resident, code::invalidate),
            (Lane::Sparse, code::invalidate_sparse),
            (Lane::Fixed, code::invalidate_fixed),
        ] {
            for va in [PC, 0x2000, 0x4000, 0x8000_4000] {
                let mut m = Machine::new(lane, code::INVALIDATE, runner, code::invalidate_fixed);
                super::super::execution::select_clock(revision);
                m.cpu.set_r32(29, va as i32);
                m.warm(1);
                warm_icache(&[GuestPc::new(0x8000_4000)]);
                let before = cpi::icache_tags();
                let applies = revision == Issue || matches!(lane, Lane::Dynamic | Lane::Fixed);
                let refilled = applies && va == PC && revision == Block;
                let cleared = applies && va >= PC && !refilled;
                m.slice(1);
                assert_eq!(
                    m.cycles,
                    if refilled { 50 } else { 1 },
                    "{lane:?} {revision:?} {va:x}"
                );
                assert_eq!(cpi::icache_tags() != before, cleared);
                assert_eq!(
                    cpi::block_fetch_cost(va, va & 0x1fff_ffff, 1),
                    if cleared { 49 } else { 0 }
                );
                assert_eq!(cpi::icache_tags(), before);
            }
        }
    }
}

#[test]
fn an_excluded_branch_is_verified_but_not_fetched() {
    for lane in [Lane::Fixed, Lane::Dynamic] {
        let mut m = Machine::new(lane, code::COLD, code::cold, code::cold_fixed);
        cpi::set_issue_timing(Some(cpi::TransferPolicy::Carry));
        let run = run_attempt(&mut m, code::cold_fixed, 1, 64);
        assert_eq!(run.instructions, 63);
        assert_eq!(take_mmio_stall_cycles(), 8 * 49);
        assert_eq!(cpi::block_fetch_cost(PC + 256, 0x2100, 1), 49);
        if lane == Lane::Fixed {
            cpi::reset_icache();
            put_physical_word(&mut m.ram, 0x2100, 0);
            let refused = run_attempt(&mut m, code::cold_fixed, 1, 64);
            assert_eq!(refused.instructions, 0);
            assert!(matches!(refused.exit, BlockExit::ImageChanged { .. }));
            assert_eq!(take_mmio_stall_cycles(), 0);
            assert_eq!(cpi::block_fetch_cost(PC, 0x2000, 1), 49);
        }
    }
}

#[test]
fn failed_slot_restores_both_tags_of_a_cold_pair() {
    for (lane, runner) in [
        (Lane::Dynamic, code::bad_split as GeneratedBankFn),
        (Lane::Resident, code::bad_split),
        (Lane::Sparse, code::bad_split_sparse),
        (Lane::Fixed, code::bad_split_fixed),
    ] {
        let mut m = Machine::new(lane, code::BAD_SPLIT, runner, code::bad_split_fixed);
        cpi::set_issue_timing(Some(cpi::TransferPolicy::Carry));
        cpi::retire_straight(code::SLIP[2]);
        warm_icache(&[GuestPc::new(PC + 0x4000), GuestPc::new(PC + 0x4020)]);
        let before = cpi::icache_tags();
        m.cpu.set_r32(4, 0x8100_0000u32 as i32);
        let run = run_attempt(&mut m, runner, 7, 2);
        assert!(matches!(run.exit, BlockExit::Fault(_)) || left_to_the_stepper(&m, &run, PC + 28));
        assert_eq!(run.instructions, 0);
        assert_eq!(cpi::icache_tags(), before);
        assert_eq!(take_mmio_stall_cycles(), 0);
        assert_eq!(cpi::predecessor(), Some(code::SLIP[2]));
    }
}
