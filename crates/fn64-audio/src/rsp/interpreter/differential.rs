//! Compare the cached engine with instruction-by-instruction issue, including
//! continuation state that a final register or PCM comparison would miss.

use super::tests::encode_imem_bytes;
use super::*;
use crate::rsp::VuState;

const BREAK: u32 = 13;

struct Seed(u64);

impl Seed {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn vu(&mut self, case: usize) -> VuState {
        let mut state = VuState::new();
        let values = [i16::MIN, i16::MAX, -1, 0, 1, -2, 0x4000, -0x4000];
        let accumulators = [
            -(1 << 47),
            (1 << 47) - 1,
            -0x8000_0001,
            0x7fff_ffff,
            -0x8000_0000,
            0x8000_0000,
            0xffff,
            -1,
        ];
        for (i, reg) in state.regs.r.iter_mut().enumerate() {
            *reg = std::array::from_fn(|lane| match case {
                0 => values[lane],
                1 => values[(i + lane) & 7],
                _ => self.next() as i16,
            });
        }
        for (lane, edge) in accumulators.into_iter().enumerate() {
            state
                .acc
                .set(lane, if case < 2 { edge } else { self.next() as i64 });
        }
        state.flags.vco = self.next() as u16;
        state.flags.vcc = self.next() as u16;
        state.flags.vce = self.next() as u8;
        state.div_in_loaded = case & 1 != 0;
        state.div_in = self.next() as u16;
        state.div_out = self.next() as u16;
        state
    }
}

fn compare(a: &mut RspMachine<'_>, b: &mut RspMachine<'_>, pc: u32) {
    assert_eq!(a.snapshot_state(), b.snapshot_state(), "state at {pc:#x}");
    assert_eq!(a.pipeline.cycles(), b.pipeline.cycles());
    assert_eq!(
        a.pipeline.snapshot_relative(),
        b.pipeline.snapshot_relative()
    );
    assert_eq!(a.dmem.as_bytes(), b.dmem.as_bytes(), "DMEM at {pc:#x}");
    assert_eq!(a.rdram, b.rdram);
    assert_eq!(a.take_dma_journal(), b.take_dma_journal());
    assert_eq!(a.take_rdram_writes(), b.take_rdram_writes());
    assert_eq!(a.take_unpopulated_dma(), b.take_unpopulated_dma());
    assert_eq!(a.take_signal_writes(), b.take_signal_writes());
    assert_eq!(a.take_sp_interrupt_effect(), b.take_sp_interrupt_effect());
}

fn check_slice(
    program: &CachedImemProgram,
    pc: u32,
    budget: u64,
    fast: &mut RspMachine<'_>,
    scalar: &mut RspMachine<'_>,
) -> InterpreterResult {
    let result = run_cached_imem(program, pc, fast, budget);
    let expected = run_predecoded_imem(
        program.words.as_slice(),
        program.decoded.as_slice(),
        |i| program.decoded.get(i).map(OpTiming::of),
        pc,
        scalar,
        budget,
    );
    assert_eq!(result, expected, "entry {pc:#x}, budget {budget}");
    compare(fast, scalar, pc);
    result
}

// The leading nop clears pending CP0 events. The tested word and the next
// nop then form a threaded run, with the cut immediately before BREAK.
fn sweep(words: &[u32], cases: usize) {
    let mut rng = Seed(0xb3d6_9a37_8f61_2a05);
    let mut fast = RspMachine::new(&mut []);
    let mut scalar = RspMachine::new(&mut []);
    for chunk in words.chunks(IMEM_WORDS / 4) {
        let code: Vec<_> = chunk.iter().flat_map(|&word| [0, word, 0, BREAK]).collect();
        let program = CachedImemProgram::from_be_bytes(&encode_imem_bytes(&code));
        for (i, &word) in chunk.iter().enumerate() {
            let pc = 0x1000 + 16 * i as u32;
            assert_eq!(program.straight_plain[4 * i + 1], 2, "word {word:#x}");
            for case in 0..cases {
                let state = rng.vu(case);
                let data = std::array::from_fn(|_| rng.next() as u8);
                for m in [&mut fast, &mut scalar] {
                    *m.vu() = state.clone();
                    *m.dmem.as_bytes_mut() = data;
                    m.set_reg(1, 0xffff_fff0 | case as u32);
                }
                check_slice(&program, pc, 3, &mut fast, &mut scalar);
            }
        }
    }
}

#[test]
fn every_vu_function_selector_and_operand_alias() {
    let mut words = Vec::new();
    for function in 0..64 {
        for e in 0..16 {
            for (vd, vs, vt) in [(1, 2, 3), (7, 7, 31), (31, 0, 31), (6, 4, 4), (0, 0, 0)] {
                words
                    .push(0x4a00_0000 | (e << 21) | (vt << 16) | (vs << 11) | (vd << 6) | function);
            }
        }
    }
    sweep(&words, 8);
}

#[test]
fn every_vector_transfer_element_alignment_and_wrap() {
    let mut words = Vec::new();
    for op in [0x32, 0x3a] {
        for kind in 0..12 {
            for elem in 0..16 {
                for offset in [0, 63, 64, 127] {
                    words.push(
                        (op << 26) | (1 << 21) | (31 << 16) | (kind << 11) | (elem << 7) | offset,
                    );
                }
            }
        }
    }
    sweep(&words, 16);
}

#[test]
fn mixed_loops_match_at_every_budget_and_resumed_delay() {
    let mut seed = Seed(0x1d3f_ed8a_4523_d87b);
    let mut words = Vec::new();
    for i in 0..130 {
        let r = seed.next() as u32;
        words.push(match i % 8 {
            0 => 0xc820_2000 | (r & 0x1f_07ff), // LQV
            1 => 0xe820_1800 | (r & 0x1f_07ff), // SDV
            2 => 0x8423_0000 | (r & 0xffff),    // LH
            3 => 0xac23_0000 | (r & 0xffff),    // SW
            _ => 0x4a00_0000 | (r & 0x01ff_ffff),
        });
    }
    words.push(0x2442_ffff); // addiu r2,r2,-1
    words.push(0x1440_0000 | (-(words.len() as i32) - 1) as u16 as u32);
    words.extend([0xe83f_2000, BREAK]); // SQV delay
    let program = CachedImemProgram::from_be_bytes(&encode_imem_bytes(&words));
    for cut in 1..=400 {
        let mut fast = RspMachine::new(&mut []);
        let mut scalar = RspMachine::new(&mut []);
        let state = seed.vu(2);
        for m in [&mut fast, &mut scalar] {
            *m.vu() = state.clone();
            m.set_reg(1, 0xff0);
            m.set_reg(2, 4);
            m.set_sp_status_raw(fn64_runtime::SP_STATUS_SINGLE_STEP);
        }
        let mut pc = 0x1000;
        for budget in [cut, 1, 1, 65, 63, 4096] {
            let result = check_slice(&program, pc, budget, &mut fast, &mut scalar);
            if result.reason == RspExitReason::Broke {
                break;
            }
            assert_eq!(result.reason, RspExitReason::StepLimit);
            pc = result.pc;
        }
        assert_eq!(fast.reg(2), 0);
    }
}

#[test]
fn shared_image_distinguishes_checkpoint_lengths_and_busy_cache() {
    let words = [
        0,
        0x2401_1234,
        0x2421_0001,
        0x4008_2000,
        0x3108_4000,
        0x1500_0002,
        0x4080_2000,
        BREAK,
        BREAK,
    ];
    let program = CachedImemProgram::from_be_bytes(&encode_imem_bytes(&words));
    assert_eq!(
        (program.straight_plain[1], program.straight_ckpt[1]),
        (4, 2)
    );
    for locked in [false, false, true] {
        let _guard = locked.then(|| program.transitions.lock().unwrap());
        check_slice(
            &program,
            0x1000,
            100,
            &mut RspMachine::new(&mut []),
            &mut RspMachine::new(&mut []),
        );
        let mut fast = RspMachine::new(&mut []);
        let mut scalar = RspMachine::new(&mut []);
        let (r, stop) = program.run_checkpointed_slice(0x1000, &mut fast, 100, 0);
        assert_eq!(stop, RspCheckpointStop::Checkpoint);
        assert_eq!(r, run_imem(&words, 0x1000, &mut scalar, 3));
        compare(&mut fast, &mut scalar, r.pc);
        let (zero, stop) = program.run_checkpointed_slice(r.pc, &mut fast, 100, r.steps);
        assert_eq!((zero.steps, stop), (0, RspCheckpointStop::Checkpoint));
        compare(&mut fast, &mut scalar, r.pc);
        let (end, _) = program.run_checkpointed_slice(r.pc, &mut fast, 100, 0);
        assert_eq!(end, run_imem(&words, r.pc, &mut scalar, 100));
        compare(&mut fast, &mut scalar, r.pc);
    }
}

#[test]
fn watched_poll_matches_scalar_at_stop_and_release() {
    let words = [0x4008_2000, 0x3108_0080, 0x1100_fffd, 0, BREAK];
    let program = CachedImemProgram::from_be_bytes(&encode_imem_bytes(&words));
    for budget in [65, 66, 67, 128, 4096, 65536] {
        let mut fast = RspMachine::new(&mut []);
        let mut scalar = RspMachine::new(&mut []);
        let (r, wait) = program.run_watched_slice(0x1000, &mut fast, budget, 0);
        assert_eq!(wait, Some(RspSliceWait::Poll(RspPoll::Signal)));
        assert_eq!(r, run_imem(&words, 0x1000, &mut scalar, r.steps));
        compare(&mut fast, &mut scalar, r.pc);
        fast.set_sp_status_raw(0x80);
        scalar.set_sp_status_raw(0x80);
        let end = check_slice(&program, r.pc, 100, &mut fast, &mut scalar);
        assert_eq!(end.reason, RspExitReason::Broke);
    }
}

#[test]
fn delay_slot_dma_replaces_live_image_then_resumes_at_jump_target() {
    let mut bank = encode_imem_bytes(&[
        0x4081_0000,
        0x4082_0800,
        0x0800_0408,
        0x4083_1000,
        0,
        0,
        0,
        0,
        0x2404_0001,
        0,
        0x4081_0000,
        0x4085_0800,
        0x4083_1800,
        BREAK,
    ]);
    let mut reference_bank = bank;
    let mut cache = ImemProgramCache::new();
    let mut a = [0; 32];
    let mut b = a;
    let mut fast = RspMachine::new(&mut a);
    let mut scalar = RspMachine::new(&mut b);
    for m in [&mut fast, &mut scalar] {
        m.rdram[..4].copy_from_slice(&0x2404_0042u32.to_le_bytes());
        m.set_reg(1, 0x1020);
        m.set_reg(3, 7);
        m.set_reg(5, 16);
    }
    let (boot, _) = cache.get_or_compile_with_generation(&bank, 0);
    let r = check_slice(&boot, 0x1000, 8, &mut fast, &mut scalar);
    assert_eq!(r.reason, RspExitReason::SwapOverlay);
    fast.complete_imem_dma(&mut bank);
    scalar.complete_imem_dma(&mut reference_bank);
    assert_eq!(bank, reference_bank);
    let (overlay, _) = cache.get_or_compile_with_generation(&bank, 0);
    assert_eq!(cache.misses(), 2);
    let r = check_slice(&overlay, r.pc, 8, &mut fast, &mut scalar);
    assert_eq!(fast.reg(4), 0x42);
    assert_eq!(r.reason, RspExitReason::ImemDmaWrite);
    fast.complete_imem_dma_write(&bank);
    scalar.complete_imem_dma_write(&reference_bank);
    let end = check_slice(&overlay, r.pc, 8, &mut fast, &mut scalar);
    assert_eq!(end.reason, RspExitReason::Broke);
    assert_eq!(fast.rdram[..8], fast.rdram[16..24]);
}

#[test]
fn dma_rectangles_match_byte_copies_at_bank_and_backing_edges() {
    for len in [8, 24, 256, 4088, 4096] {
        for mem in [0, 8, 4080, 4088] {
            for dram in [0, 4096, 8176, 8192] {
                for read in [true, false] {
                    let mut ram: [u8; 8192] = std::array::from_fn(|i| (i ^ (i >> 3)) as u8);
                    let mut expected_ram = ram;
                    let mut expected_bank = std::array::from_fn(|i| (i ^ (i >> 4) ^ 0xa5) as u8);
                    let mut m = RspMachine::new(&mut ram);
                    *m.dmem.as_bytes_mut() = expected_bank;
                    m.set_dma_mem(mem as u32);
                    m.set_dma_dram(dram as u32);
                    let descriptor = (16 << 20) | (2 << 12) | (len - 1) as u32;
                    if read {
                        m.dma_read(descriptor);
                    } else {
                        m.dma_write(descriptor);
                    }
                    for line in 0..3 {
                        for byte in 0..len {
                            let sp = (mem + line * len + byte) & 4095;
                            let address = dram + line * (len + 16) + byte;
                            if read {
                                expected_bank[sp] = expected_ram.get(address).copied().unwrap_or(0);
                            } else if let Some(dst) = expected_ram.get_mut(address) {
                                *dst = expected_bank[sp];
                            }
                        }
                    }
                    assert_eq!(m.dmem.as_bytes(), &expected_bank);
                    assert_eq!(m.rdram, &expected_ram);
                }
            }
        }
    }
}

#[test]
fn poll_cannot_ignore_the_last_dpc_release_moving() {
    // An END into a stable SP_STATUS loop. Starting the watched tail right
    // after END leaves an unresolved release until the next issue.
    let words = [0x4082_4800, 0x4000_2000, 0x1000_fffe, 0];
    let program = CachedImemProgram::from_be_bytes(&encode_imem_bytes(&words));
    for budget in [65, 66] {
        let mut a = [0; 32];
        let mut b = a;
        let mut fast = RspMachine::new(&mut a);
        let mut scalar = RspMachine::new(&mut b);
        for m in [&mut fast, &mut scalar] {
            m.set_reg(2, 16);
            m.set_loader_cycles(10);
        }
        let (r, wait) = program.run_pollable_slice(0x1000, &mut fast, budget);
        if budget == 65 {
            assert_eq!((wait, r.steps), (None, budget));
        } else {
            assert_eq!((wait, r.steps), (Some(RspPoll::Signal), 4));
        }
        assert_eq!(r, run_imem(&words, 0x1000, &mut scalar, r.steps));
        compare(&mut fast, &mut scalar, r.pc);
        assert_eq!(fast.take_dp_submissions(), scalar.take_dp_submissions());
    }
}

#[test]
fn vector_writes_at_watched_boundary_match_scalar() {
    let words = [0, 0xe822_2000, 0xe823_1c01, 0xe824_1603, 0xe825_0f07, BREAK];
    let program = CachedImemProgram::from_be_bytes(&encode_imem_bytes(&words));
    let mut fast = RspMachine::new(&mut []);
    let mut scalar = RspMachine::new(&mut []);
    let state = Seed(0x3b8e_0b43_6852_0769).vu(2);
    for m in [&mut fast, &mut scalar] {
        m.set_reg(1, 0xff0);
        *m.vu() = state.clone();
    }
    check_slice(&program, 0x1000, 6, &mut fast, &mut scalar);
}
