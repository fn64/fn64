//! RSP side of the skipped cold boot. See DESIGN and HARDWARE-AMBIGUITY.
use fn64_audio::rsp::{
    interpreter::run_imem,
    runtime::{RspArchitecturalState, RspMachine},
    RspExitReason,
};
use fn64_runtime::{
    rdram::DEFAULT_RDRAM_SIZE, DmaDirection, Ipl3Build, PiDeviceAddress, PiDmaRequest,
    PiDomainTiming, PiTimingModel, RcpPiTiming, RdramAddr, RdramViewMut, RspMemAddr, RspMemory,
};

use fn64_runtime::RSP_MEMORY_BANK_SIZE as BANK_SIZE;
const BOOT_DMA_LEN: u32 = 1 << 20;

pub(super) fn handoff(
    ipl3: Ipl3Build,
    rom: &[u8],
    timing: Option<PiDomainTiming>,
) -> Option<RspArchitecturalState> {
    if ipl3 != Ipl3Build::Cic6105Or7105 {
        return None;
    }
    let timing = timing.expect("6105 IPL3 requires a normalized cartridge header");
    let entry = u32::from_be_bytes(rom[8..12].try_into().unwrap()) & 0x1fff_ffff;
    let dma = PiDmaRequest {
        direction: DmaDirection::ToRdram,
        dram_addr: RdramAddr::from_offset(entry),
        device: PiDeviceAddress::RomOffset(0x1000),
        len: BOOT_DMA_LEN,
    };
    let cpu_cycles = RcpPiTiming.completion_latency(dma, timing).get();
    let mut scratch = vec![0; DEFAULT_RDRAM_SIZE];
    // IPL3 relocates itself to 4 before starting the PI transfer. The RSP
    // reads a word there and samples the first 4 KiB at physical 0x400.
    let mut view = RdramViewMut::from_storage(&mut scratch);
    view.write_logical_bytes(RdramAddr::from_offset(4), &rom[0x554..0x888]);
    let overlap = 0x1400usize.saturating_sub(entry as usize);
    if overlap != 0 {
        let sample = rom
            .get(0x1000..0x1000 + overlap)
            .expect("truncated 6105 cartridge DMA sample");
        view.write_logical_bytes(dma.dram_addr, sample);
    }
    let mut machine = RspMachine::new(&mut scratch);
    machine.load_dmem_logical(rom[..BANK_SIZE].try_into().unwrap());
    // Pre-program DMA pointer inferred from first-task observations.
    machine.set_dma_dram(0x3d8);
    let code = &rom[0x7d4..0x874];
    let words: Vec<_> = code
        .chunks_exact(4)
        .map(|word| u32::from_be_bytes(word.try_into().unwrap()))
        .collect();
    let start = run_imem(&words, 0x1000, &mut machine, 11);
    assert_eq!(start.reason, RspExitReason::StepLimit);
    assert_eq!(start.pc, 0x102c);
    release_after_dma(&mut machine, &words, start.pc, cpu_cycles * 2 / 3);
    let write = run_imem(&words, start.pc, &mut machine, 2048);
    assert_eq!(write.reason, RspExitReason::ImemDmaWrite);
    let mut imem = [0; BANK_SIZE];
    imem[..code.len()].copy_from_slice(code);
    machine.complete_imem_dma_write(&imem);
    let halt = run_imem(&words, machine.ctx.resume_address, &mut machine, 16);
    assert_eq!(halt.reason, RspExitReason::Broke);
    Some(machine.snapshot_architectural_state())
}

fn release_after_dma(machine: &mut RspMachine<'_>, words: &[u32], pc: u32, cycles: u64) {
    // This digest's two branches and their slots poll SP_SEMAPHORE and
    // decrement r5 once. Measure one iteration with the live pipeline.
    let before = machine.reg(5);
    let poll = run_imem(words, pc, machine, 2);
    assert_eq!(poll.reason, RspExitReason::StepLimit);
    assert_eq!(poll.pc, pc);
    assert_eq!(machine.reg(5), before - 1);
    let polls = u32::try_from(cycles / poll.rsp_cycles).unwrap();
    machine.set_reg(
        5,
        before
            .checked_sub(polls)
            .expect("6105 PI transfer exceeded RSP poll budget"),
    );
    assert_eq!(machine.write_cp0(7, 0), None);
}

pub(super) fn finish(ipl3: Ipl3Build, memory: &mut RspMemory) {
    // Measured IPL3 exit loops. The 6105 stores its end pointer, while
    // the 6103 fills with ones before replacing the first IMEM word.
    let fill = match ipl3 {
        Ipl3Build::Cic6103Or7103 => u32::MAX,
        Ipl3Build::Cic6105Or7105 => 0xa400_2000,
        _ => return,
    };
    let mut bank = [0; BANK_SIZE];
    for word in bank.chunks_exact_mut(4) {
        word.copy_from_slice(&fill.to_be_bytes());
    }
    memory
        .write_bytes(RspMemAddr::from_register(0), &bank)
        .unwrap();
    if ipl3 == Ipl3Build::Cic6103Or7103 {
        bank[..4].copy_from_slice(&0x17d7u32.to_be_bytes());
    }
    memory
        .write_bytes(RspMemAddr::from_register(0x1000), &bank)
        .unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_runtime::RspMemoryBank;

    #[test]
    fn ipl3_rsp_fast_forward_agrees_with_repeated_polls() {
        // Synthetic loop. A never-taken branch with a decrement in its
        // slot and an unconditional back edge with an empty slot.
        let words = [0x1400_0001, 0x24a5_ffff, 0x1000_fffd, 0];
        let mut a = [0; BANK_SIZE];
        let mut b = [0; BANK_SIZE];
        let mut slow = RspMachine::new(&mut a);
        let mut fast = RspMachine::new(&mut b);
        for rsp in [&mut slow, &mut fast] {
            rsp.set_reg(5, 100);
            assert_eq!(rsp.read_cp0(7), 0);
        }
        let elapsed = run_imem(&words, 0x1000, &mut slow, 40);
        assert_eq!(elapsed.pc, 0x1000);
        assert_eq!(slow.reg(5), 80);
        release_after_dma(&mut fast, &words, 0x1000, elapsed.rsp_cycles);
        assert_eq!(fast.reg(5), slow.reg(5));
        assert_eq!(fast.read_cp0(7), 0);
    }

    #[test]
    fn ipl3_rsp_exit_overwrites_both_banks_without_changing_other_builds() {
        let mut memory = RspMemory::new();
        assert!(handoff(Ipl3Build::Unrecognized, &[0; BANK_SIZE], None).is_none());
        finish(Ipl3Build::Cic6105Or7105, &mut memory);
        for bank in [RspMemoryBank::Dmem, RspMemoryBank::Imem] {
            assert!(memory
                .bank(bank)
                .chunks_exact(4)
                .all(|bytes| bytes == 0xa400_2000u32.to_be_bytes()));
        }
    }

    #[test]
    fn ipl3_rsp_6103_clears_both_banks_to_ones_then_writes_the_first_imem_word() {
        let mut memory = RspMemory::new();
        finish(Ipl3Build::Cic6103Or7103, &mut memory);
        assert!(memory
            .bank(RspMemoryBank::Dmem)
            .iter()
            .all(|&byte| byte == 0xff));
        let imem = memory.bank(RspMemoryBank::Imem);
        assert_eq!(&imem[..4], &0x17d7u32.to_be_bytes());
        assert!(imem[4..].iter().all(|&byte| byte == 0xff));
    }

    #[test]
    fn ipl3_rsp_other_builds_leave_cold_memory_alone() {
        for ipl3 in [Ipl3Build::Cic6102Or7101, Ipl3Build::Unrecognized] {
            let mut memory = RspMemory::new();
            let before = memory.snapshot();
            finish(ipl3, &mut memory);
            assert_eq!(memory.snapshot(), before);
        }
    }
}
