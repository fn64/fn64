//! #1160: an RSP that waits for a signal and counts how long stands still until
//! the CPU signals or the count is over. Both clocks give it the same guest time
//! however often the host asks for time.
use super::*;
use fn64_runtime::device::{SP_STATUS_SIGNALS, SP_STATUS_SIGNAL_0, SP_STATUS_SIGNAL_1};
use fn64_runtime::TimingRevision;

const SP_STATUS: u64 = 0xffff_ffff_a404_0010;
const SET_SIG0: u32 = 1 << 10;
const CLR_SIG1: u32 = 1 << 11;
const SET_SIG1: u32 = 1 << 12;
const SET_SIG2: u32 = 1 << 14;
const COUNT: u32 = 10_000;
const COUNTER: usize = 17;
const S1: u32 = COUNTER as u32;

/// Set signal 0, then wait for signal 1 for `count` passes, store the passes left
/// and stop: nemu64-test 3.0.0, `rsp/mod.rs`, `ParallelRunning`.
const fn program(count: u32) -> [u32; 12] {
    [
        0x2402_0000 | SET_SIG0,
        0x4082_2000, // mtc0 v0, SP_STATUS
        0x2400_0000 | S1 << 16 | count,
        0x4010_2000, // mfc0 s0, SP_STATUS
        0x3210_0000 | SP_STATUS_SIGNAL_1,
        0x1600_0004, // bne s0, zero, +4
        0,
        0x2631_ffff, // addiu s1, s1, -1
        0x1e20_fffa, // bgtz s1, -6
        0,
        0xac11_0000, // sw s1, 0(zero)
        0x0000_000d,
    ]
}

fn select(clock: TimingRevision) {
    use fn64_cpu_runtime::cpi::{set_issue_timing, TransferPolicy};
    set_issue_timing((clock == TimingRevision::Issue).then_some(TransferPolicy::Carry));
}

fn start(clock: TimingRevision, words: &[u32]) -> Vec<u8> {
    select(clock);
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    let mut rdram = vec![0u8; 0x1000];
    super::dispatch_b::kick_poll_program(&mut rdram, words);
    rdram
}

fn write_status(command: u32) {
    assert!(crate::pi::write_live_device_mmio(SP_STATUS, command));
}

fn signals() -> u32 {
    crate::pi::live_sp_status() & SP_STATUS_SIGNALS
}

/// The first word of DMEM: the passes that were left.
fn stored() -> u32 {
    with_host(|host| {
        let dmem = host.device_fabric.rsp_memory().bank(fn64_runtime::RspMemoryBank::Dmem);
        u32::from_be_bytes(dmem[..4].try_into().unwrap())
    })
}

fn halted_at() -> Option<u64> {
    with_host(|host| {
        let done = |kind: &_| matches!(kind, fn64_runtime::DeviceTraceKind::RcpTaskComplete(_));
        let mut trace = host.device_fabric.trace().iter();
        trace.find(|event| done(&event.kind)).map(|event| event.at.get())
    })
}

/// Advance the host by `stride` until the RSP halts: `(when, passes left)`.
fn finish(stride: u64) -> (u64, u32) {
    while halted_at().is_none() {
        assert!(crate::sim_time() < 2_000_000, "the RSP never halted");
        crate::advance_virtual_time(crate::sim_time() + stride);
    }
    assert!(!lle_poll_pending());
    (halted_at().unwrap(), stored())
}

const CLOCKS: [TimingRevision; 2] = [TimingRevision::Block, TimingRevision::Issue];
const STRIDES: [u64; 4] = [1_000_000, 97, 1_500, 100_000];

/// Do `events`, `(instant, SP_STATUS commands)`, and run to the end. Every clock and
/// host must see the same.
fn outcome(events: &[(u64, &[u32])]) -> (u64, u32) {
    let run = |clock, stride: u64| {
        let _rdram = start(clock, &program(COUNT));
        assert!(lle_poll_pending(), "the RSP gave up before the CPU ran");
        for (at, commands) in events {
            while crate::sim_time() < *at {
                crate::advance_virtual_time((crate::sim_time() + stride).min(*at));
            }
            commands.iter().copied().for_each(write_status);
        }
        finish(stride)
    };
    let first = run(CLOCKS[0], STRIDES[0]);
    for clock in CLOCKS {
        for stride in STRIDES {
            assert_eq!(run(clock, stride), first, "{clock:?} {stride}");
        }
    }
    first
}

/// When the program halts by itself, from the interpreter alone.
fn unwatched_end() -> u64 {
    let mut machine = fn64_audio::rsp::runtime::RspMachine::new(&mut []);
    let run = fn64_audio::rsp::run_imem(&program(COUNT), 0, &mut machine, 1 << 20);
    assert_eq!(run.reason, fn64_audio::rsp::RspExitReason::Broke);
    fn64_audio::rsp::rsp_cycles_to_master(run.rsp_cycles)
}

fn pass_master() -> f64 {
    unwatched_end() as f64 / f64::from(COUNT)
}

/// Before #1160 every signal came too late: the RSP had counted to zero in the kick.
#[test]
fn s1160_a_signal_ends_the_wait_with_the_passes_it_left() {
    for at in [200, 5_000, 50_000] {
        let (halted, left) = outcome(&[(at, &[SET_SIG1])]);
        assert!((at..at + 100).contains(&halted), "signal at {at}, halt at {halted}");
        let passes = at as f64 / pass_master();
        let counted = f64::from(COUNT - left);
        assert!((counted - passes).abs() < 3.0, "at {at}: {counted} passes, not {passes}");
    }
}

#[test]
fn s1160_nobody_signals_and_the_count_runs_out_on_time() {
    let (halted, left) = outcome(&[]);
    assert_eq!(left, 0);
    // The pipeline starts out empty where the RSP goes on, once at the retry and once
    // at the end.
    let end = unwatched_end();
    assert!(halted.abs_diff(end) <= 16, "halted at {halted}, not {end}");
}

/// The CPU takes the signal back with the next store. No time passes between them.
#[test]
fn s1160_a_pulse_is_seen() {
    let held = outcome(&[(5_000, &[SET_SIG1])]);
    assert_eq!(outcome(&[(5_000, &[SET_SIG1, CLR_SIG1])]), held);
}

/// Another signal is none of the program's business.
#[test]
fn s1160_another_signal_does_not_end_the_wait() {
    let (halted, left) = outcome(&[]);
    let (after, still) = outcome(&[(5_000, &[SET_SIG2]), (9_000, &[SET_SIG2 >> 1])]);
    assert_eq!(left, still);
    assert!(after.abs_diff(halted) <= 32, "{after} {halted}");
}

/// Around the end of the count, a later signal never leaves more passes, and one
/// behind it changes nothing.
#[test]
fn s1160_a_signal_near_the_end_of_the_count() {
    let (end, _) = outcome(&[]);
    let pass = pass_master() as u64 + 1;
    let mut before = u32::MAX;
    for early in (0..=4 * pass).rev().step_by(3) {
        let at = end - early;
        let (halted, left) = outcome(&[(at, &[SET_SIG1])]);
        assert!(left <= before, "{early} before the end: {left} after {before}");
        assert!(left <= 5 && halted <= end + pass, "{early}: {left} at {halted}, end {end}");
        before = left;
    }
    assert_eq!(before, 0);
}

/// Signal 0, which the program sets in front of the wait, comes in its own cycle and
/// not with the kick. A CPU that takes it back afterwards has the last word.
#[test]
fn s1160_a_signal_in_front_of_the_wait_keeps_its_cycle() {
    for clock in CLOCKS {
        let _rdram = start(clock, &program(COUNT));
        assert_eq!(signals(), 0, "{clock:?}");
        let set_at = crate::next_device_deadline().unwrap();
        assert!((1..32).contains(&set_at), "{clock:?} {set_at}");
        crate::advance_virtual_time(set_at);
        assert_eq!(signals(), SP_STATUS_SIGNAL_0, "{clock:?}");
        crate::advance_virtual_time(5_000);
        write_status(1 << 9);
        crate::advance_virtual_time(40_000);
        assert_eq!(signals(), 0, "{clock:?}");
        assert!(lle_poll_pending());
        abandon_lle_poll();
    }
}

/// A signal that arrives while the RSP is still ahead of the clock.
#[test]
fn s1160_a_signal_right_after_the_kick() {
    let (halted, left) = outcome(&[(1, &[SET_SIG1])]);
    assert!(halted < 400 && left > COUNT - 40, "{left} at {halted}");
}

#[test]
fn s1160_a_halt_stops_the_count_where_it_stands() {
    for clock in CLOCKS {
        let _rdram = start(clock, &program(COUNT));
        crate::advance_virtual_time(50_000);
        write_status(fn64_runtime::device::SP_SET_HALT);
        assert!(!lle_poll_pending());
        let left = with_host(|host| match &host.rsp_interpreter_state {
            RspInterpreterStateEvidenceSnapshot::Exact(state) => state.gprs()[COUNTER],
            other => panic!("{clock:?}: {other:?}"),
        });
        let passes = 50_000.0 / pass_master();
        assert!((f64::from(COUNT - left) - passes).abs() < 3.0, "{clock:?}: {left}");
        crate::advance_virtual_time(400_000);
        assert_eq!((halted_at(), stored()), (None, 0), "{clock:?}");
    }
}

/// The CPU sees HALT when the program ends, not when the RSP goes on. nemu64-test
/// starts its next program as soon as it reads HALT.
#[test]
fn s1160_halt_shows_when_the_program_ends_and_the_next_can_start() {
    use fn64_runtime::{SP_STATUS_BROKE, SP_STATUS_HALT};
    let stopped = || crate::pi::live_sp_status() & (SP_STATUS_HALT | SP_STATUS_BROKE);
    for clock in CLOCKS {
        let _rdram = start(clock, &program(COUNT));
        crate::advance_virtual_time(5_000);
        write_status(SET_SIG1);
        assert!(!lle_poll_pending());
        while stopped() == 0 {
            assert_eq!(halted_at(), None, "{clock:?}");
            crate::advance_virtual_time(crate::sim_time() + 1);
        }
        assert_eq!(stopped(), SP_STATUS_HALT | SP_STATUS_BROKE);
        assert_eq!(halted_at(), Some(crate::sim_time()), "{clock:?}");
        crate::pi::set_live_sp_pc(0);
        write_status(CLR_SIG1 | 1);
        assert!(lle_poll_pending(), "{clock:?}");
        abandon_lle_poll();
    }
}

/// The retained state survives a save state anywhere in the wait.
#[test]
fn s1160_a_restored_wait_goes_on_as_if_never_saved() {
    use fn64_runtime::state_codec::{StateCodec, StateReader};
    for clock in CLOCKS {
        for signal in [None, Some(90_000)] {
            let run = |saves: bool| {
                let _rdram = start(clock, &program(COUNT));
                for at in [10, 30_000, 60_000, 90_000] {
                    crate::advance_virtual_time(at);
                    if saves {
                        let mut bytes = Vec::new();
                        save_lle_poll().unwrap().encode(&mut bytes);
                        abandon_lle_poll();
                        let mut reader = StateReader::new(&bytes);
                        load_lle_poll(StateCodec::decode(&mut reader).unwrap());
                        reader.finish().unwrap();
                    }
                    if signal == Some(at) {
                        write_status(SET_SIG1);
                    }
                }
                finish(1_000)
            };
            assert_eq!(run(true), run(false), "{clock:?} {signal:?}");
        }
    }
}

/// Not a wait of either kind (`poll.rs`): it reads SP_STATUS and counts, but nothing
/// ends it. It must run on past every look for a wait, 4,096 steps and more, and
/// into the instruction bound, as before #1160.
#[test]
#[should_panic(expected = "instruction admission bound")]
fn s1160_a_loop_that_only_reads_and_counts_is_no_wait() {
    start(TimingRevision::Block, &[0x4002_2000, 0x1000_fffe, 0x2463_0001]);
}
