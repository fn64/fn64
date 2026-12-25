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
    complete_ipl3_write(&mut machine, rom);
    let halt = run_imem(&words, machine.ctx.resume_address, &mut machine, 16);
    assert_eq!(halt.reason, RspExitReason::Broke);
    Some(machine.snapshot_architectural_state())
}

// Latched registers from the transfer at cartridge offsets 0x848..0x868.
// The full handoff checks the interpreted request against this shape.
const WRITEBACK: fn64_runtime::SpDmaRequest = fn64_runtime::SpDmaRequest {
    direction: fn64_runtime::SpDmaDirection::RspToRdram,
    mem_addr: RspMemAddr::from_register(0x1120),
    dram_addr: RdramAddr::from_offset(0x2fb1f0),
    encoded_len: 0xfe81_7000,
};

/// The IMEM bytes that IPL3 sends to RDRAM before the CPU clears both SP banks.
#[derive(Clone, Copy)]
pub struct Ipl3RspWriteback<'a>(&'a [u8]);

impl<'a> Ipl3RspWriteback<'a> {
    pub fn from_rom(rom: &'a [u8]) -> Option<Self> {
        (Ipl3Build::identify(rom) == Ipl3Build::Cic6105Or7105).then(|| Self::for_6105(rom))
    }

    pub(crate) fn for_6105(rom: &'a [u8]) -> Self {
        // Two consumer positions imply the same contiguous IMEM mapping
        // for this window (HARDWARE-AMBIGUITY §10).
        Self(&rom[0x738..0x738 + WRITEBACK.total_bytes()])
    }

    fn rows(self) -> impl Iterator<Item = std::ops::Range<u32>> {
        let stride = WRITEBACK.line_len() + WRITEBACK.skip();
        (0..WRITEBACK.line_count()).map(move |i| {
            let start = WRITEBACK.dram_addr.offset() + (i * stride) as u32;
            start..start + WRITEBACK.line_len() as u32
        })
    }

    pub fn overlapping_row(self, span: std::ops::Range<u32>) -> Option<std::ops::Range<u32>> {
        if span.is_empty() {
            return None;
        }
        self.rows()
            .find(|row| row.start < span.end && span.start < row.end)
    }

    pub fn install(self, storage: &mut [u8]) {
        let end = self.rows().last().unwrap().end as usize;
        assert!(
            storage.len() >= end,
            "6105 IPL3 writeback requires {end:#x} bytes"
        );
        let mut view = RdramViewMut::from_storage(storage);
        for (row, bytes) in self.rows().zip(self.0.chunks_exact(WRITEBACK.line_len())) {
            view.write_logical_bytes(RdramAddr::from_offset(row.start), bytes);
        }
    }
}

fn complete_ipl3_write(machine: &mut RspMachine<'_>, rom: &[u8]) {
    let state = machine.snapshot_architectural_state();
    let request = fn64_runtime::SpDmaRequest {
        direction: fn64_runtime::SpDmaDirection::RspToRdram,
        mem_addr: RspMemAddr::from_register(state.dma_mem_address()).dma_aligned(),
        dram_addr: RdramAddr::from_offset(state.dma_dram_address() & 0x00ff_fff8),
        encoded_len: state.dma_write_length(),
    };
    assert_eq!(request, WRITEBACK, "unexpected 6105 IPL3 IMEM DMA");
    let mut imem = [0; BANK_SIZE];
    let start = request.mem_addr.offset();
    imem[start..start + request.total_bytes()].copy_from_slice(Ipl3RspWriteback::for_6105(rom).0);
    machine.complete_imem_dma_write(&imem);
    assert!(machine.take_unpopulated_dma().is_empty());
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

/// The 6105/7105 RSP program stores its end pointer through both SP banks.
const IPL3_6105_SP_FILL: u32 = 0xa400_2000;

/// SP DMEM then IMEM, big-endian, as a measured IPL3 leaves them when the
/// entry point runs. `None` for a build whose exit is unmeasured.
pub fn post_ipl3_sp_banks(ipl3: Ipl3Build) -> Option<[[u8; BANK_SIZE]; 2]> {
    if ipl3 == Ipl3Build::Cic6105Or7105 {
        let mut bank = [0; BANK_SIZE];
        for word in bank.chunks_exact_mut(4) {
            word.copy_from_slice(&IPL3_6105_SP_FILL.to_be_bytes());
        }
        return Some([bank, bank]);
    }
    ipl3.sp_exit().map(|exit| exit.banks())
}

pub(super) fn finish(ipl3: Ipl3Build, memory: &mut RspMemory) {
    // `load_rom` installs these two exits only; the corpus session adds the
    // rest through `install_ipl3_sp_exit`.
    if !matches!(
        ipl3,
        Ipl3Build::Cic6103Or7103 | Ipl3Build::Cic6105Or7105
    ) {
        return;
    }
    let [dmem, imem] = post_ipl3_sp_banks(ipl3).expect("6103 and 6105 exits are measured");
    for (base, bank) in [(0, dmem), (0x1000, imem)] {
        memory
            .write_bytes(RspMemAddr::from_register(base), &bank)
            .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_runtime::RspMemoryBank;

    #[test]
    fn ipl3_rsp_writeback_preserves_each_strided_imem_row() {
        let rom: [u8; BANK_SIZE] = std::array::from_fn(|i| (i ^ (i >> 8)) as u8);
        let mut storage = vec![0x5a; DEFAULT_RDRAM_SIZE];
        let mut machine = RspMachine::new(&mut storage);
        machine.set_dma_mem(0x1120);
        machine.set_dma_dram(0x2fb1f0);
        assert_eq!(
            machine.dma_write(0xfe81_7000),
            Some(RspExitReason::ImemDmaWrite)
        );
        complete_ipl3_write(&mut machine, &rom);
        drop(machine);
        let mut live = vec![0x5a; DEFAULT_RDRAM_SIZE];
        let writeback = Ipl3RspWriteback::for_6105(&rom);
        assert_eq!(writeback.overlapping_row(0x2fb1f4..0x2fb1f4), None);
        writeback.install(&mut live);
        assert!(live == storage, "boot writeback differs from SP DMA");
        let view = fn64_runtime::RdramView::from_storage(&storage);
        for row in 0..24 {
            let destination = 0x2fb1f0 + row * 0xff0;
            let source = 0x738 + row as usize * 8;
            assert_eq!(
                view.read_logical_bytes(RdramAddr::from_offset(destination), 8),
                rom[source..source + 8],
                "row {row}"
            );
            assert_eq!(view.read_u8(RdramAddr::from_offset(destination - 1)), 0x5a);
            assert_eq!(view.read_u8(RdramAddr::from_offset(destination + 8)), 0x5a);
        }
    }

    #[test]
    #[should_panic(expected = "unexpected 6105 IPL3 IMEM DMA")]
    fn ipl3_rsp_writeback_rejects_a_different_imem_source() {
        let mut storage = vec![0; DEFAULT_RDRAM_SIZE];
        let mut machine = RspMachine::new(&mut storage);
        machine.set_dma_mem(0x1100);
        machine.set_dma_dram(0x2fb1f0);
        assert_eq!(
            machine.dma_write(0xfe81_7000),
            Some(RspExitReason::ImemDmaWrite)
        );
        complete_ipl3_write(&mut machine, &[0; BANK_SIZE]);
    }

    #[test]
    #[should_panic(expected = "6105 IPL3 writeback requires")]
    fn ipl3_rsp_writeback_rejects_short_storage() {
        Ipl3RspWriteback::for_6105(&[0; BANK_SIZE]).install(&mut [0; 64]);
    }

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
