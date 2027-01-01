//! Frozen-host replay. Build with cargo test --release -p fn64-audio --lib
//! --no-run, then run that test executable from a private capture directory
//! with --ignored --nocapture bench_rsp_graphics (or audio, uninterrupted).
//! Inputs are initial_{dmem,imem}.bin (logical banks), rdram_raw.bin (native
//! words) and state.json (entry PC, RspMachineCaptureV1). The raw-kick modes
//! mirror the slice limits in dispatch_lle. Only cached execution is timed.
//! Setup, validation and overlay service are outside the measured interval.

use super::*;
use crate::rsp::runtime::RspMachineState;
use std::time::{Duration, Instant};

enum Mode {
    Graphics,
    Audio,
    Uninterrupted,
}

impl Mode {
    fn run(
        &self,
        program: &CachedImemProgram,
        pc: u32,
        machine: &mut RspMachine<'_>,
        ran: u64,
    ) -> InterpreterResult {
        match self {
            Self::Audio => {
                run_cached_imem(program, pc, machine, 4096u64.saturating_sub(ran).max(1))
            }
            Self::Graphics if program.has_status_checkpoints() => {
                program
                    .run_checkpointed_slice(pc, machine, 65536u64.saturating_sub(ran).max(1), ran)
                    .0
            }
            Self::Graphics => program.run_watched_slice(pc, machine, 65536, ran).0,
            Self::Uninterrupted => run_cached_imem(program, pc, machine, 1 << 20),
        }
    }
}

fn service(machine: &mut RspMachine<'_>, imem: &mut [u8; IMEM_BYTES], reason: RspExitReason) {
    match reason {
        RspExitReason::SwapOverlay => machine.complete_imem_dma(imem),
        RspExitReason::ImemDmaWrite => machine.complete_imem_dma_write(imem),
        RspExitReason::Broke | RspExitReason::Halted | RspExitReason::StepLimit => (),
        reason => panic!("unexpected {reason:?}"),
    }
}

#[test]
#[ignore = "manual release benchmark with a private graphics task"]
fn bench_rsp_graphics() {
    replay(Mode::Graphics);
}

#[test]
#[ignore = "manual release benchmark with a private audio task"]
fn bench_rsp_audio() {
    replay(Mode::Audio);
}

#[test]
#[ignore = "manual release benchmark with a private task, cutting only at host exits"]
fn bench_rsp_uninterrupted() {
    replay(Mode::Uninterrupted);
}

fn replay(mode: Mode) {
    const REPEATS: usize = 101;
    let read = |name: &str| std::fs::read(name).unwrap();
    let (entry, wire) = serde_json::from_slice(&read("state.json")).unwrap();
    let state = RspMachineState::from_capture_v1(wire).unwrap();
    let imem: [u8; IMEM_BYTES] = read("initial_imem.bin").try_into().unwrap();
    let dmem = read("initial_dmem.bin").try_into().unwrap();
    let initial = read("rdram_raw.bin");
    let mut rdram = initial.clone();
    let mut cache = ImemProgramCache::new();
    let mut samples = Vec::new();
    let mut expected_steps = None;
    let mut cuts = Vec::new();
    for i in 0..=REPEATS {
        rdram.copy_from_slice(&initial);
        let mut machine = RspMachine::new(&mut rdram);
        machine.restore_state(state.clone());
        machine.load_dmem_logical(&dmem);
        let mut bank = imem;
        let mut pc = entry;
        let mut elapsed = Duration::ZERO;
        let mut steps = 0;
        let mut ran = 0;
        loop {
            if ran == 0 {
                machine.capture_signal_writes();
            }
            let program = cache.get_or_compile(&bank);
            let started = Instant::now();
            let result = mode.run(&program, pc, &mut machine, ran);
            elapsed += started.elapsed();
            ran += result.steps;
            steps += result.steps;
            pc = result.pc;
            assert!(steps < (1 << 25));
            service(&mut machine, &mut bank, result.reason);
            let signals = if result.reason == RspExitReason::StepLimit {
                assert!(ran != 0, "replay stalled");
                ran = 0;
                Some(machine.take_signal_writes())
            } else {
                None
            };
            if i == 0 {
                cuts.push((
                    result,
                    machine.snapshot_state(),
                    machine.pipeline.snapshot_relative(),
                    *machine.dmem.as_bytes(),
                    signals,
                ));
            }
            if matches!(result.reason, RspExitReason::Broke | RspExitReason::Halted) {
                break;
            }
        }
        std::hint::black_box(&machine);
        assert_eq!(steps, *expected_steps.get_or_insert(steps));
        if i > 0 {
            samples.push(elapsed);
            continue;
        }

        // Reuse the same allocation because deferred DPC history is tied to
        // RDRAM storage identity. Never print captured state on a mismatch.
        let writes = machine.take_rdram_writes();
        let dma = machine.take_dma_journal();
        let unpopulated = machine.take_unpopulated_dma();
        let signals = machine.take_signal_writes();
        let final_ram = machine.rdram.to_vec();
        drop(machine);
        rdram.copy_from_slice(&initial);
        let mut scalar = RspMachine::new(&mut rdram);
        scalar.restore_state(state.clone());
        scalar.load_dmem_logical(&dmem);
        scalar.capture_signal_writes();
        let mut pc = entry;
        let mut reference_bank = imem;
        for (cut, (result, regs, pipe, data, signals)) in cuts.iter().enumerate() {
            if result.steps != 0 {
                let program = cache.get_or_compile(&reference_bank);
                assert_eq!(
                    run_imem(program.words.as_slice(), pc, &mut scalar, result.steps),
                    *result,
                    "cut {cut}"
                );
            }
            pc = result.pc;
            service(&mut scalar, &mut reference_bank, result.reason);
            if let Some(writes) = signals {
                assert!(
                    scalar.take_signal_writes() == *writes,
                    "signals at cut {cut}"
                );
                scalar.capture_signal_writes();
            }
            assert!(scalar.snapshot_state() == *regs, "registers at cut {cut}");
            assert!(
                scalar.pipeline.snapshot_relative() == *pipe,
                "pipeline at cut {cut}"
            );
            assert!(scalar.dmem.as_bytes() == data, "DMEM at cut {cut}");
        }
        assert!(scalar.take_rdram_writes() == writes);
        assert!(scalar.take_dma_journal() == dma);
        assert!(scalar.take_unpopulated_dma() == unpopulated);
        assert!(scalar.take_signal_writes() == signals);
        assert!(scalar.rdram == final_ram);
        assert!(reference_bank == bank);
    }
    samples.sort_unstable();
    let seconds = samples[samples.len() / 2].as_secs_f64();
    let steps = expected_steps.unwrap();
    eprintln!(
        "steps={steps} images={} cuts={} median={seconds:.9}s steps/s={:.0}",
        cache.len(),
        cuts.len(),
        steps as f64 / seconds
    );
}
