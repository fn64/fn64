//! Capture-only RSP task model (`#765e`).
//!
//! Boot capture executes no RSP microcode. A CPU-launched RSP task is modeled
//! as completing on the capture instruction clock with no RDRAM side effects,
//! so capture can continue into code the guest loads after its first RSP frame.
//!
//! This module is private to `boot_capture`, and `fn64-runtime`,
//! `fn64-cpu-runtime`, and `fn64-abi` cannot depend on `fn64-discover-core`
//! without a Cargo dependency cycle, so the model cannot reach the live path.
//!
//! Soundness rests on three fail-closed rules:
//! - only `OSTask` types `M_GFXTASK` and `M_AUDTASK` are modeled; any other
//!   task type (for example RSP-side decompression) is a loud fault;
//! - RDRAM the RSP would have written stays unwritten, so executing it trips
//!   `BootCaptureError::ExecutedUnwrittenRdram`;
//! - SP DMEM/IMEM contents become unknown after every modeled task, so CPU
//!   reads or SP->RDRAM DMA of RSP-produced scratchpad data fault loudly.

use std::cell::Cell;

/// `OSTask` header offset in SP DMEM loaded by `osSpTaskLoad` (libultra
/// manual, "osSpTaskLoad"): the task structure occupies the last 64 bytes.
const OS_TASK_DMEM_OFFSET: usize = 0x0fc0;
const M_GFXTASK: u32 = 1;
const M_AUDTASK: u32 = 2;

pub(super) const SP_MEM_WORDS: usize = 0x2000 / 4;

const SP_STATUS_HALT: u32 = 1 << 0;
const SP_STATUS_BROKE: u32 = 1 << 1;
const SP_STATUS_INTR_ON_BREAK: u32 = 1 << 6;
/// `SP_STATUS` signal 2, which libultra names `SP_STATUS_TASKDONE`.
const SP_STATUS_TASKDONE: u32 = 1 << 9;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ModeledRspTaskKind {
    Graphics,
    Audio,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RspModelFault {
    /// The `OSTask` type word in DMEM was never loaded by the CPU.
    TaskHeaderUnloaded,
    GraphicsTaskInFlight,
    /// `OSTask.type` names a task whose RDRAM effects are not modeled.
    UnsupportedTaskType { raw_type: u32 },
    /// SP DMA would move RSP-produced (unknown) scratchpad words into RDRAM.
    UnknownScratchpadToRdram { sp_mem_offset: u32 },
    /// SP DMA would read or write past 8 MiB RDRAM.
    DmaOutOfRdram { dram_phys: u32 },
    /// SP DMA started without rewriting `SP_MEM_ADDR`/`SP_DRAM_ADDR` since
    /// the previous transfer, whose post-transfer values are not modeled.
    DmaAddressUnknown,
}

impl std::fmt::Display for RspModelFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::GraphicsTaskInFlight => write!(f, "SP halt or launch during modeled graphics execution"),
            Self::TaskHeaderUnloaded => {
                write!(f, "RSP task launched before its OSTask header was loaded into DMEM")
            }
            Self::UnsupportedTaskType { raw_type } => write!(
                f,
                "RSP task type {raw_type} is not modeled (only M_GFXTASK and M_AUDTASK)"
            ),
            Self::UnknownScratchpadToRdram { sp_mem_offset } => write!(
                f,
                "SP DMA to RDRAM reads unknown SP memory at offset 0x{sp_mem_offset:04x}"
            ),
            Self::DmaOutOfRdram { dram_phys } => {
                write!(f, "SP DMA touches RDRAM 0x{dram_phys:08x} beyond 8 MiB")
            }
            Self::DmaAddressUnknown => write!(
                f,
                "SP DMA started without rewriting SP_MEM_ADDR/SP_DRAM_ADDR after a previous transfer"
            ),
        }
    }
}

/// What the model knows about one SP DMEM/IMEM word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SpWordState {
    /// Established by a measured IPL3 exit, a CPU store or RDRAM->SP DMA.
    Known(u32),
    /// Cold memory whose value no measured IPL3 exit establishes. A read is
    /// answered with the run's fill and recorded.
    UnmeasuredCold,
    /// A modeled task ran and its microcode's writes are unmodeled.
    UnknownPostTask,
}

/// SP DMEM/IMEM as observed by the CPU.
pub(super) struct SpScratchpad {
    words: Vec<SpWordState>,
    cold_fill: u32,
    cold_read: Cell<bool>,
}

impl SpScratchpad {
    /// The memory the entry point finds: `banks` is DMEM then IMEM as a
    /// measured IPL3 leaves them, and `cold_fill` answers for the rest.
    pub(super) fn for_boot(banks: Option<[[u8; 0x1000]; 2]>, cold_fill: u32) -> Self {
        let words = match banks {
            Some(banks) => banks
                .as_flattened()
                .as_chunks::<4>()
                .0
                .iter()
                .map(|word| SpWordState::Known(u32::from_be_bytes(*word)))
                .collect(),
            None => vec![SpWordState::UnmeasuredCold; SP_MEM_WORDS],
        };
        Self {
            words,
            cold_fill,
            cold_read: Cell::new(false),
        }
    }

    pub(super) fn state(&self, word_index: usize) -> SpWordState {
        self.words[word_index]
    }

    /// The value a CPU load or SP->RDRAM DMA moves, or `None` if an unmodeled
    /// task may have written the word.
    pub(super) fn read(&self, word_index: usize) -> Option<u32> {
        match self.words[word_index] {
            SpWordState::Known(value) => Some(value),
            SpWordState::UnmeasuredCold => {
                self.cold_read.set(true);
                Some(self.cold_fill)
            }
            SpWordState::UnknownPostTask => None,
        }
    }

    /// Whether any [`Self::read`] was answered from the cold fill.
    pub(super) fn cold_read(&self) -> bool {
        self.cold_read.get()
    }

    pub(super) fn write(&mut self, word_index: usize, value: u32) {
        self.words[word_index] = SpWordState::Known(value);
    }

    fn forget_all(&mut self) {
        self.words.fill(SpWordState::UnknownPostTask);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SpDmaDirection {
    RdramToSp,
    SpToRdram,
}

/// One CPU-initiated SP DMA, decoded from `SP_RD_LEN`/`SP_WR_LEN` per the
/// public RSP register documentation: bits 0..12 length-1 (rounded up to
/// 8 bytes), bits 12..20 count-1, bits 20..32 RDRAM skip between rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SpDmaRequest {
    sp_mem_addr: u32,
    dram_addr: u32,
    row_len: u32,
    rows: u32,
    skip: u32,
    direction: SpDmaDirection,
}

/// One word moved by an [`SpDmaRequest`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SpDmaWord {
    pub(super) sp_word_index: usize,
    pub(super) dram_phys: u32,
}

impl SpDmaRequest {
    pub(super) fn direction(&self) -> SpDmaDirection {
        self.direction
    }

    /// Post-transfer `SP_MEM_ADDR` and `SP_DRAM_ADDR` readback values matching
    /// `fn64_runtime::device::SpDmaRequest::readback_at_end`: each address is
    /// one past the last byte moved (wrapping inside the selected 4 KiB SP bank
    /// and 24-bit RDRAM window), with no trailing skip after the final row.
    pub(super) const fn readback_at_end(self) -> (u32, u32) {
        let bank = self.sp_mem_addr & 0x1000;
        let mem = (self.sp_mem_addr & 0x0ff8).wrapping_add(self.rows.wrapping_mul(self.row_len));
        let last_row = (self.rows - 1).wrapping_mul(self.row_len.wrapping_add(self.skip));
        let dram = self
            .dram_addr
            .wrapping_add(last_row)
            .wrapping_add(self.row_len);
        (bank | (mem & 0x0ff8), dram & 0x00ff_fff8)
    }

    pub(super) fn words(&self, rdram_len: u32) -> Result<Vec<SpDmaWord>, RspModelFault> {
        let bank = self.sp_mem_addr & 0x1000;
        let mut mem = self.sp_mem_addr & 0x0ff8;
        let mut dram = self.dram_addr;
        let mut out = Vec::with_capacity((self.rows * self.row_len / 4) as usize);
        for _ in 0..self.rows {
            for offset in (0..self.row_len).step_by(4) {
                let dram_phys = dram.wrapping_add(offset);
                if dram_phys.checked_add(4).is_none_or(|end| end > rdram_len) {
                    return Err(RspModelFault::DmaOutOfRdram { dram_phys });
                }
                let sp_offset = bank | ((mem + offset) & 0x0fff);
                out.push(SpDmaWord {
                    sp_word_index: (sp_offset >> 2) as usize,
                    dram_phys,
                });
            }
            mem = (mem + self.row_len) & 0x0fff;
            dram = dram.wrapping_add(self.row_len).wrapping_add(self.skip);
        }
        Ok(out)
    }
}

/// What a write to `SP_STATUS` did, for the caller to apply to MI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SpStatusWriteEffect {
    pub(super) clear_sp_interrupt: bool,
    pub(super) raise_sp_interrupt: bool,
    pub(super) raise_dp_interrupt: bool,
}

/// `mem_addr`/`dram_addr` are the latched next-transfer write registers:
/// `None` from reset until written and again after each DMA so starting a DMA
/// without fresh addresses still fails closed with `DmaAddressUnknown`.
/// `readback_mem_addr`/`readback_dram_addr` match live `SpDmaReadback`:
/// `Some(0)` on reset, updated to `Some(readback_at_end)` when each CPU SP DMA
/// commits (a write latches for the next transfer and does not alter readback
/// until that transfer runs), and invalidated to `None` beside
/// `scratchpad.forget_all()` whenever a modeled task runs because unmodeled
/// RSP microcode DMAs would overwrite them on hardware.
pub(super) struct SpRegisterFile {
    mem_addr: Option<u32>,
    dram_addr: Option<u32>,
    readback_mem_addr: Option<u32>,
    readback_dram_addr: Option<u32>,
    status: u32,
    pending_dma: Option<SpDmaRequest>,
    modeled_tasks: u32,
    modeled_graphics_task_ran: bool,
    graphics_quantum: Option<u64>,
    sp_due: Option<u64>,
    dp_due: Option<u64>,
}

impl SpRegisterFile {
    pub(super) fn new() -> Self {
        Self {
            mem_addr: None,
            dram_addr: None,
            readback_mem_addr: Some(0),
            readback_dram_addr: Some(0),
            status: SP_STATUS_HALT,
            pending_dma: None,
            modeled_tasks: 0,
            modeled_graphics_task_ran: false,
            graphics_quantum: None,
            sp_due: None,
            dp_due: None,
        }
    }

    pub(super) fn readback_mem_addr(&self) -> Option<u32> {
        self.readback_mem_addr
    }

    pub(super) fn readback_dram_addr(&self) -> Option<u32> {
        self.readback_dram_addr
    }

    pub(super) fn status(&self) -> u32 {
        self.status
    }

    pub(super) fn modeled_tasks(&self) -> u32 {
        self.modeled_tasks
    }

    pub(super) fn modeled_graphics_task_ran(&self) -> bool {
        self.modeled_graphics_task_ran
    }

    pub(super) fn set_mem_addr(&mut self, value: u32) {
        self.mem_addr = Some(value & 0x1ff8);
    }

    pub(super) fn set_dram_addr(&mut self, value: u32) {
        self.dram_addr = Some(value & 0x00ff_fff8);
    }

    pub(super) fn queue_dma(
        &mut self,
        len_reg: u32,
        direction: SpDmaDirection,
    ) -> Result<(), RspModelFault> {
        let (Some(sp_mem_addr), Some(dram_addr)) = (self.mem_addr.take(), self.dram_addr.take())
        else {
            return Err(RspModelFault::DmaAddressUnknown);
        };
        self.pending_dma = Some(SpDmaRequest {
            sp_mem_addr,
            dram_addr,
            row_len: ((len_reg & 0x0fff) | 7) + 1,
            rows: ((len_reg >> 12) & 0xff) + 1,
            skip: (len_reg >> 20) & 0x0ff8,
            direction,
        });
        Ok(())
    }

    pub(super) fn take_pending_dma(&mut self) -> Option<SpDmaRequest> {
        self.pending_dma.take()
    }

    pub(super) fn complete_dma(&mut self, request: SpDmaRequest) {
        let (mem, dram) = request.readback_at_end();
        self.readback_mem_addr = Some(mem);
        self.readback_dram_addr = Some(dram);
    }

    pub(super) fn for_capture(config: super::BootCaptureConfigV1) -> Self {
        let mut regs = Self::new();
        if config.rsp_launch_policy == super::RspLaunchPolicyV1::AsyncGraphicsV1 {
            // Capture policy, not measured hardware latency (HARDWARE-AMBIGUITY §70).
            regs.graphics_quantum =
                Some(u64::from(config.vi_cadence.instructions_per_vi_field()).div_ceil(256));
        }
        regs
    }

    fn finish_sp(&mut self, effect: &mut SpStatusWriteEffect) {
        self.status |= SP_STATUS_HALT | SP_STATUS_BROKE | SP_STATUS_TASKDONE;
        effect.raise_sp_interrupt |= self.status & SP_STATUS_INTR_ON_BREAK != 0;
    }

    fn invalidate_sp_outputs(&mut self, scratchpad: &mut SpScratchpad) {
        scratchpad.forget_all();
        self.readback_mem_addr = None;
        self.readback_dram_addr = None;
    }

    pub(super) fn advance(
        &mut self,
        now: u64,
        scratchpad: &mut SpScratchpad,
    ) -> SpStatusWriteEffect {
        let mut effect = SpStatusWriteEffect::default();
        if self.dp_due.is_some_and(|due| now >= due) {
            self.dp_due = None;
            effect.raise_dp_interrupt = true;
        }
        if self.sp_due.is_some_and(|due| now >= due) {
            self.sp_due = None;
            // CPU stores and DMA can reestablish words and readbacks after
            // launch, but unmodeled microcode may overwrite them before SP stops.
            self.invalidate_sp_outputs(scratchpad);
            self.finish_sp(&mut effect);
            // Equal stages and one active SP guarantee the previous DP has
            // retired by this boundary, even for back-to-back launches.
            debug_assert!(self.dp_due.is_none());
            self.dp_due = Some(now + self.graphics_quantum.expect("scheduled graphics task"));
        }
        effect
    }

    pub(super) fn write_status(
        &mut self,
        value: u32,
        scratchpad: &mut SpScratchpad,
        now: u64,
    ) -> Result<SpStatusWriteEffect, RspModelFault> {
        let launch = value & 0x03 == 0x01;
        if self.sp_due.is_some() && clear_set_pair(value, 1, 2).is_some() {
            return Err(RspModelFault::GraphicsTaskInFlight);
        }
        let task = if launch {
            Some(classify_loaded_task(scratchpad)?)
        } else {
            None
        };
        let mut effect = SpStatusWriteEffect::default();
        if let Some(halt) = clear_set_pair(value, 0x0001, 0x0002) {
            if halt {
                self.status |= SP_STATUS_HALT;
            }
        }
        if value & 0x0004 != 0 {
            self.status &= !SP_STATUS_BROKE;
        }
        match clear_set_pair(value, 0x0008, 0x0010) {
            Some(true) => effect.raise_sp_interrupt = true,
            Some(false) => effect.clear_sp_interrupt = true,
            None => {}
        }
        apply_pair(&mut self.status, value, 0x0080, 0x0100, SP_STATUS_INTR_ON_BREAK);
        for signal in 0..8u32 {
            apply_pair(
                &mut self.status,
                value,
                1 << (9 + signal * 2),
                1 << (10 + signal * 2),
                1 << (7 + signal),
            );
        }
        if let Some(kind) = task {
            let graphics = kind == ModeledRspTaskKind::Graphics;
            self.modeled_graphics_task_ran |= graphics;
            if let Some(quantum) = self.graphics_quantum.filter(|_| graphics) {
                // A launch-store DP interrupt lets a preempting receiver clear
                // busy before the launcher publishes it, losing the completion.
                self.status &= !(SP_STATUS_HALT | SP_STATUS_BROKE | SP_STATUS_TASKDONE);
                self.sp_due = Some(now + quantum);
            } else {
                self.finish_sp(&mut effect);
                effect.raise_dp_interrupt = graphics;
            }
            self.invalidate_sp_outputs(scratchpad);
            self.modeled_tasks += 1;
        }
        Ok(effect)
    }
}

/// `SP_STATUS` clear/set write pairs: `Some(true)` sets, `Some(false)` clears,
/// and writing both bits (like neither) changes nothing, matching `HALT`.
fn clear_set_pair(value: u32, clear_bit: u32, set_bit: u32) -> Option<bool> {
    match (value & clear_bit != 0, value & set_bit != 0) {
        (true, false) => Some(false),
        (false, true) => Some(true),
        _ => None,
    }
}

fn apply_pair(status: &mut u32, value: u32, clear_bit: u32, set_bit: u32, status_bit: u32) {
    match clear_set_pair(value, clear_bit, set_bit) {
        Some(true) => *status |= status_bit,
        Some(false) => *status &= !status_bit,
        None => {}
    }
}

fn classify_loaded_task(scratchpad: &SpScratchpad) -> Result<ModeledRspTaskKind, RspModelFault> {
    match scratchpad.state(OS_TASK_DMEM_OFFSET >> 2) {
        SpWordState::UnmeasuredCold | SpWordState::UnknownPostTask => {
            Err(RspModelFault::TaskHeaderUnloaded)
        }
        SpWordState::Known(M_GFXTASK) => Ok(ModeledRspTaskKind::Graphics),
        SpWordState::Known(M_AUDTASK) => Ok(ModeledRspTaskKind::Audio),
        SpWordState::Known(raw_type) => Err(RspModelFault::UnsupportedTaskType { raw_type }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cold() -> SpScratchpad {
        SpScratchpad::for_boot(None, 0)
    }

    fn loaded(task_type: u32) -> SpScratchpad {
        let mut sp = cold();
        sp.write(OS_TASK_DMEM_OFFSET >> 2, task_type);
        sp
    }

    #[test]
    fn async_graphics_completion_forgets_in_flight_stores_and_dma_readback() {
        let config = super::super::BootCaptureConfigV1 {
            rsp_launch_policy: super::super::RspLaunchPolicyV1::AsyncGraphicsV1,
            vi_cadence: super::super::BootCaptureViCadenceV2::Realistic250k,
            ..Default::default()
        };
        let mut regs = SpRegisterFile::for_capture(config);
        let mut sp = loaded(M_GFXTASK);
        regs.write_status(0x105, &mut sp, 0).unwrap();
        sp.write(0, 42);
        sp.write(0x1000 / 4, 43);
        regs.set_mem_addr(0x40);
        regs.set_dram_addr(0x2000);
        regs.queue_dma(7, SpDmaDirection::RdramToSp).unwrap();
        let dma = regs.take_pending_dma().unwrap();
        regs.complete_dma(dma);

        assert_eq!(regs.advance(976, &mut sp), SpStatusWriteEffect::default());
        assert_eq!(sp.read(0), Some(42));
        assert_eq!(sp.read(0x1000 / 4), Some(43));
        assert_eq!(regs.readback_mem_addr(), Some(0x48));
        assert_eq!(regs.readback_dram_addr(), Some(0x2008));

        assert!(regs.advance(977, &mut sp).raise_sp_interrupt);
        assert_eq!(sp.read(0), None);
        assert_eq!(sp.read(0x1000 / 4), None);
        assert_eq!(regs.readback_mem_addr(), None);
        assert_eq!(regs.readback_dram_addr(), None);

        sp.write(0, 44);
        assert!(regs.advance(1954, &mut sp).raise_dp_interrupt);
        assert_eq!(sp.read(0), Some(44));
    }

    #[test]
    fn async_graphics_status_and_pending_dp_are_independent() {
        let config = super::super::BootCaptureConfigV1 {
            rsp_launch_policy: super::super::RspLaunchPolicyV1::AsyncGraphicsV1,
            ..Default::default()
        };
        let mut regs = SpRegisterFile::for_capture(config);
        let mut sp = loaded(M_GFXTASK);
        let done = SP_STATUS_HALT | SP_STATUS_BROKE | SP_STATUS_TASKDONE;
        let none = SpStatusWriteEffect::default();
        assert_eq!(regs.write_status(0x105, &mut sp, 10), Ok(none));
        assert_eq!(regs.status() & done, 0);
        assert_eq!(
            regs.write_status(1, &mut sp, 11),
            Err(RspModelFault::GraphicsTaskInFlight)
        );
        assert_eq!(regs.advance(141, &mut sp), none);
        assert!(
            regs.write_status(0x88, &mut sp, 141)
                .unwrap()
                .clear_sp_interrupt
        );
        assert_eq!(regs.advance(142, &mut sp), none); // INTR_ON_BREAK cleared before completion
        assert_eq!(regs.status() & done, done);
        let mut sp = loaded(M_GFXTASK);
        assert_eq!(regs.write_status(0x105, &mut sp, 143), Ok(none));
        assert_eq!(regs.advance(273, &mut sp), none);
        assert_eq!(
            regs.advance(274, &mut sp),
            SpStatusWriteEffect {
                raise_dp_interrupt: true,
                ..none
            }
        );
        assert_eq!(regs.status() & done, 0);
        assert_eq!(
            regs.advance(275, &mut sp),
            SpStatusWriteEffect {
                raise_sp_interrupt: true,
                ..none
            }
        );
        assert!(
            regs.write_status(8, &mut sp, 276)
                .unwrap()
                .clear_sp_interrupt
        );
        assert!(regs.advance(407, &mut sp).raise_dp_interrupt);
        assert_eq!(regs.advance(408, &mut sp), none);
        let effect = regs.write_status(5, &mut loaded(M_AUDTASK), 409).unwrap();
        assert!(effect.raise_sp_interrupt && !effect.raise_dp_interrupt);
    }

    #[test]
    fn graphics_task_completes_with_sp_and_dp_interrupts_and_forgets_scratchpad() {
        let mut regs = SpRegisterFile::new();
        let mut sp = loaded(M_GFXTASK);
        sp.write(0, 0x1234_5678);
        assert!(!regs.modeled_graphics_task_ran());
        regs.write_status(0x0100, &mut sp, 0).unwrap();
        let effect = regs.write_status(0x0001 | 0x0004, &mut sp, 0).unwrap();
        assert!(effect.raise_sp_interrupt && effect.raise_dp_interrupt);
        assert!(regs.modeled_graphics_task_ran());
        assert_eq!(
            regs.status() & (SP_STATUS_HALT | SP_STATUS_BROKE | SP_STATUS_TASKDONE),
            SP_STATUS_HALT | SP_STATUS_BROKE | SP_STATUS_TASKDONE
        );
        assert_eq!(sp.state(0), SpWordState::UnknownPostTask);
        assert_eq!(sp.read(0), None);
        assert_eq!((regs.readback_mem_addr(), regs.readback_dram_addr()), (None, None));
        assert_eq!(regs.modeled_tasks(), 1);
    }

    #[test]
    fn audio_task_raises_no_dp_interrupt() {
        let mut regs = SpRegisterFile::new();
        let mut sp = loaded(M_AUDTASK);
        let effect = regs.write_status(0x0001, &mut sp, 0).unwrap();
        assert!(!effect.raise_dp_interrupt && !effect.raise_sp_interrupt);
        assert!(!regs.modeled_graphics_task_ran());
        assert_eq!((regs.readback_mem_addr(), regs.readback_dram_addr()), (None, None));
    }

    #[test]
    fn unmodeled_task_types_and_unloaded_headers_fault() {
        let mut regs = SpRegisterFile::new();
        for raw_type in [0, 3, 4, 7, 0xffff_ffff] {
            let mut sp = loaded(raw_type);
            assert_eq!(
                regs.write_status(0x0001, &mut sp, 0),
                Err(RspModelFault::UnsupportedTaskType { raw_type })
            );
        }
        assert_eq!(
            regs.write_status(0x0001, &mut cold(), 0),
            Err(RspModelFault::TaskHeaderUnloaded)
        );
        assert_eq!(regs.modeled_tasks(), 0);
    }

    #[test]
    fn measured_words_are_known_and_only_cold_reads_are_recorded() {
        let mut banks = [[0u8; 0x1000]; 2];
        banks[1][..4].copy_from_slice(&6103u32.to_be_bytes());
        let measured = SpScratchpad::for_boot(Some(banks), 0xa5a5_5a5a);
        assert_eq!(measured.read(0x1000 >> 2), Some(6103));
        assert_eq!(measured.state(0), SpWordState::Known(0));
        assert!(!measured.cold_read());

        let mut unmeasured = SpScratchpad::for_boot(None, 0xa5a5_5a5a);
        unmeasured.write(1, 7);
        assert_eq!(unmeasured.read(1), Some(7));
        assert!(!unmeasured.cold_read());
        assert_eq!(unmeasured.read(2), Some(0xa5a5_5a5a));
        assert!(unmeasured.cold_read());
    }

    #[test]
    fn clearing_and_setting_halt_together_is_not_a_launch() {
        let mut regs = SpRegisterFile::new();
        let mut sp = cold();
        assert!(regs.write_status(0x0003, &mut sp, 0).is_ok());
        assert_eq!(regs.modeled_tasks(), 0);
    }

    #[test]
    fn dma_rows_wrap_within_the_selected_bank_and_apply_skip() {
        let mut regs = SpRegisterFile::new();
        regs.set_mem_addr(0x1ff8);
        regs.set_dram_addr(0x0010_0000);
        regs.queue_dma((1 << 12) | 0x7, SpDmaDirection::RdramToSp).unwrap();
        let words = regs.take_pending_dma().unwrap().words(0x0080_0000).unwrap();
        let pairs: Vec<(usize, u32)> = words.iter().map(|w| (w.sp_word_index, w.dram_phys)).collect();
        assert_eq!(
            pairs,
            vec![
                (0x1ff8 >> 2, 0x0010_0000),
                (0x1ffc >> 2, 0x0010_0004),
                (0x1000 >> 2, 0x0010_0008),
                (0x1004 >> 2, 0x0010_000c),
            ]
        );
        regs.set_mem_addr(0);
        regs.set_dram_addr(0x0020_0000);
        regs.queue_dma((0x10 << 20) | (1 << 12) | 0x7, SpDmaDirection::SpToRdram).unwrap();
        let words = regs.take_pending_dma().unwrap().words(0x0080_0000).unwrap();
        assert_eq!(words[2].dram_phys, 0x0020_0018);
    }

    #[test]
    fn dma_without_fresh_addresses_faults_and_readback_tracks_completed_end() {
        let mut regs = SpRegisterFile::new();
        assert_eq!(
            (regs.readback_mem_addr(), regs.readback_dram_addr()),
            (Some(0), Some(0))
        );
        assert_eq!(
            regs.queue_dma(7, SpDmaDirection::RdramToSp),
            Err(RspModelFault::DmaAddressUnknown)
        );
        // Writing the latches does not change readback before a transfer runs
        // (double-buffered SP DMA registers matching live `SpDmaReadback`).
        regs.set_mem_addr(0x1ff8);
        regs.set_dram_addr(0x0010_0000);
        assert_eq!(
            (regs.readback_mem_addr(), regs.readback_dram_addr()),
            (Some(0), Some(0))
        );
        // Two 8-byte rows with 0x10 skip: IMEM wraps 0x1ff8 + 16 -> 0x1008,
        // DRAM advances by (2-1)*(8+0x10) + 8 = 0x20 (no trailing skip).
        regs.queue_dma((0x10 << 20) | (1 << 12) | 7, SpDmaDirection::RdramToSp)
            .unwrap();
        let req = regs.take_pending_dma().unwrap();
        regs.complete_dma(req);
        assert_eq!(
            (regs.readback_mem_addr(), regs.readback_dram_addr()),
            (Some(0x1008), Some(0x0010_0020))
        );
        // Starting another DMA without fresh writes still fails closed.
        assert_eq!(
            regs.queue_dma(7, SpDmaDirection::SpToRdram),
            Err(RspModelFault::DmaAddressUnknown)
        );
        // A modeled task invalidates readback until the next CPU SP DMA commits.
        let mut sp = loaded(M_GFXTASK);
        regs.write_status(0x0001, &mut sp, 0).unwrap();
        assert_eq!((regs.readback_mem_addr(), regs.readback_dram_addr()), (None, None));
        regs.set_mem_addr(0x0040);
        regs.set_dram_addr(0x0020_0000);
        // Latching addresses alone does not restore readback.
        assert_eq!((regs.readback_mem_addr(), regs.readback_dram_addr()), (None, None));
        regs.queue_dma(0x0f, SpDmaDirection::RdramToSp).unwrap();
        let req2 = regs.take_pending_dma().unwrap();
        regs.complete_dma(req2);
        assert_eq!(
            (regs.readback_mem_addr(), regs.readback_dram_addr()),
            (Some(0x0050), Some(0x0020_0010))
        );
    }

    #[test]
    fn status_clear_and_set_together_change_nothing() {
        let mut regs = SpRegisterFile::new();
        let mut sp = cold();
        regs.write_status(0x0100 | (1 << 10), &mut sp, 0).unwrap();
        let before = regs.status();
        let effect = regs
            .write_status(
                0x0008 | 0x0010 | 0x0080 | 0x0100 | (1 << 9) | (1 << 10),
                &mut sp,
                0,
            )
            .unwrap();
        assert_eq!(regs.status(), before);
        assert_eq!(effect, SpStatusWriteEffect::default());
    }

    #[test]
    fn dma_past_eight_mib_faults() {
        let mut regs = SpRegisterFile::new();
        regs.set_mem_addr(0);
        regs.set_dram_addr(0x007f_fff8);
        regs.queue_dma(0xf, SpDmaDirection::RdramToSp).unwrap();
        assert_eq!(
            regs.take_pending_dma().unwrap().words(0x0080_0000),
            Err(RspModelFault::DmaOutOfRdram { dram_phys: 0x0080_0000 })
        );
    }
}
