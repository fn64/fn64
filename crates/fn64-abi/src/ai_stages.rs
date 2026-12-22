//! Opt-in census of where guest PCM becomes silent (#919).
//!
//! `AudioOutputStats` says how much of the PCM the guest handed to AI was
//! nonzero. This census says what happened to a silent buffer before that: did
//! the RSP write it, did the RSP write only zeros, or did something zero it
//! after the RSP wrote it. It also reads each silent buffer again when its DMA
//! starts and completes, because fn64 copies PCM once, at the `AI_LEN` write,
//! while hardware reads RDRAM throughout the DMA.
//!
//! Arming it with [`set_audio_stage_census_enabled`] changes no guest-visible
//! state. State is bounded: two bits per 8 bytes of physical RDRAM (256 KiB)
//! and at most [`MAX_PENDING`] DMA records. Only counts leave this module,
//! never samples or addresses.

use crate::rdram_view::ProcessRdram;
use crate::task_dispatch::AUDIO_RDRAM_LEN;
use fn64_runtime::rdram::DEFAULT_RDRAM_SIZE;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ops::Range;

/// SP DMA and AI DMA both move whole 8-byte units, so one bit per unit is exact.
const UNIT: usize = 8;
const UNITS: usize = DEFAULT_RDRAM_SIZE / UNIT;
/// The AI FIFO holds two DMAs; the slack covers a completion that the fabric
/// has retired but whose notification has not been delivered yet.
const MAX_PENDING: usize = 4;

macro_rules! stage_counts {
    ($($(#[$doc:meta])* $field:ident),+ $(,)?) => {
        /// Cumulative counts since the census was armed.
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct AudioStageCounts { $($(#[$doc])* pub $field: u64),+ }

        impl AudioStageCounts {
            /// Column names, in [`Self::row`] order.
            pub const COLUMNS: &'static [&'static str] = &[$(stringify!($field)),+];

            pub fn row(&self) -> Vec<u64> {
                vec![$(self.$field),+]
            }
        }
    };
}

stage_counts! {
    /// Halfwords the RSP wrote to RDRAM while DMEM named an audio `OSTask`.
    /// This includes decoder and filter state, not only PCM.
    rsp_audio_halfwords,
    /// Those that were nonzero when the RSP stopped.
    rsp_audio_nonzero_halfwords,
    /// Buffers with a nonzero sample at the `AI_LEN` write, any part of which
    /// the RSP had written since AI last took that memory.
    loud_rsp,
    /// The same, with no part written by the RSP.
    loud_not_rsp,
    /// All-zero buffers the RSP wrote in full, with zeros only.
    silent_rsp_zero,
    /// All-zero buffers where the RSP had written a nonzero value.
    silent_rsp_overwritten,
    /// All-zero buffers the RSP wrote in part, with zeros only.
    silent_rsp_partial,
    /// All-zero buffers the RSP had not written since AI last took that memory.
    silent_not_rsp,
    /// Silent buffers read again when their DMA started.
    silent_rechecked_at_start,
    /// Those with a nonzero sample by then.
    filled_by_start,
    /// Silent buffers read again when their DMA completed.
    silent_rechecked_at_complete,
    /// Those with a nonzero sample by then.
    filled_by_complete,
    /// DMA records dropped because more than the FIFO can hold were open.
    dropped_dmas,
}

struct UnitSet(Box<[u64]>);

impl UnitSet {
    fn new() -> Self {
        Self(vec![0; UNITS.div_ceil(64)].into_boxed_slice())
    }

    fn get(&self, unit: usize) -> bool {
        self.0[unit / 64] >> (unit % 64) & 1 != 0
    }

    fn set(&mut self, unit: usize, value: bool) {
        let mask = 1 << (unit % 64);
        if value {
            self.0[unit / 64] |= mask;
        } else {
            self.0[unit / 64] &= !mask;
        }
    }
}

/// Every unit `bytes` touches, clipped to physical RDRAM.
fn units(bytes: &Range<usize>) -> Range<usize> {
    let end = bytes.end.div_ceil(UNIT).min(UNITS);
    (bytes.start / UNIT).min(end)..end
}

fn is_nonzero(bytes: &[u8]) -> bool {
    bytes.iter().any(|&byte| byte != 0)
}

struct PendingDma {
    id: fn64_runtime::AiDmaId,
    bytes: Range<usize>,
    silent: bool,
}

struct Census {
    counts: AudioStageCounts,
    /// Units the RSP wrote since AI last took them.
    rsp_wrote: UnitSet,
    /// Of those, units holding a nonzero value when the RSP stopped.
    rsp_nonzero: UnitSet,
    pending: VecDeque<PendingDma>,
}

impl Census {
    fn new() -> Self {
        Self {
            counts: AudioStageCounts::default(),
            rsp_wrote: UnitSet::new(),
            rsp_nonzero: UnitSet::new(),
            pending: VecDeque::with_capacity(MAX_PENDING),
        }
    }

    fn rsp_wrote(&mut self, rdram: &[u8], written: &[(usize, usize)], audio_task: bool) {
        for &(start, end) in written {
            for unit in units(&(start..end)) {
                let bytes = &rdram[unit * UNIT..((unit + 1) * UNIT).min(rdram.len())];
                self.rsp_wrote.set(unit, true);
                self.rsp_nonzero.set(unit, is_nonzero(bytes));
            }
            if audio_task {
                let halfwords = rdram[start..end].chunks(2);
                self.counts.rsp_audio_halfwords += halfwords.len() as u64;
                self.counts.rsp_audio_nonzero_halfwords +=
                    halfwords.filter(|halfword| is_nonzero(halfword)).count() as u64;
            }
        }
    }

    fn admitted(&mut self, rdram: &[u8], id: fn64_runtime::AiDmaId, bytes: Range<usize>) {
        let silent = !is_nonzero(&rdram[bytes.clone()]);
        let units = units(&bytes);
        let total = units.len();
        let (mut wrote, mut nonzero) = (0usize, 0usize);
        for unit in units {
            wrote += usize::from(self.rsp_wrote.get(unit));
            nonzero += usize::from(self.rsp_nonzero.get(unit));
            self.rsp_wrote.set(unit, false);
            self.rsp_nonzero.set(unit, false);
        }
        let counts = &mut self.counts;
        *match (silent, wrote) {
            (false, 0) => &mut counts.loud_not_rsp,
            (false, _) => &mut counts.loud_rsp,
            (true, 0) => &mut counts.silent_not_rsp,
            (true, _) if nonzero != 0 => &mut counts.silent_rsp_overwritten,
            (true, wrote) if wrote == total => &mut counts.silent_rsp_zero,
            (true, _) => &mut counts.silent_rsp_partial,
        } += 1;
        if self.pending.len() == MAX_PENDING {
            self.pending.pop_front();
            counts.dropped_dmas += 1;
        }
        self.pending.push_back(PendingDma { id, bytes, silent });
    }

    fn started(&mut self, rdram: &[u8], id: fn64_runtime::AiDmaId) {
        let Some(dma) = self.pending.iter().find(|dma| dma.id == id && dma.silent) else {
            return;
        };
        self.counts.silent_rechecked_at_start += 1;
        self.counts.filled_by_start += u64::from(is_nonzero(&rdram[dma.bytes.clone()]));
    }

    /// The completion notification carries no DMA id. AI completes in FIFO
    /// order, so the oldest record of this range is the one that finished.
    fn completed(&mut self, rdram: &[u8], bytes: Range<usize>) {
        let Some(at) = self.pending.iter().position(|dma| dma.bytes == bytes) else {
            return;
        };
        let dma = self.pending.remove(at).expect("position is in range");
        if dma.silent {
            self.counts.silent_rechecked_at_complete += 1;
            self.counts.filled_by_complete += u64::from(is_nonzero(&rdram[dma.bytes]));
        }
    }
}

thread_local! {
    /// Read on every AI and RSP event, so the disarmed cost is one load.
    static ARMED: Cell<bool> = const { Cell::new(false) };
    static CENSUS: RefCell<Option<Census>> = const { RefCell::new(None) };
}

/// Arm (from zero) or disarm the census on this emulation thread.
pub fn set_audio_stage_census_enabled(enabled: bool) {
    CENSUS.with(|cell| *cell.borrow_mut() = enabled.then(Census::new));
    ARMED.with(|cell| cell.set(enabled));
}

/// The counts so far, or `None` when the census is not armed.
pub fn audio_stage_counts() -> Option<AudioStageCounts> {
    CENSUS.with(|cell| cell.borrow().as_ref().map(|census| census.counts))
}

pub(crate) fn reset_for_session() {
    set_audio_stage_census_enabled(false);
}

pub(crate) fn armed() -> bool {
    ARMED.with(Cell::get)
}

fn with_census(f: impl FnOnce(&mut Census)) {
    CENSUS.with(|cell| f(cell.borrow_mut().as_mut().expect("armed census has state")));
}

/// The RSP stopped after writing the sorted, disjoint byte ranges `written`.
pub(crate) fn note_rsp_writes(rdram: &[u8], written: &[(usize, usize)], audio_task: bool) {
    if armed() {
        with_census(|census| census.rsp_wrote(rdram, written, audio_task));
    }
}

/// AI accepted a nonzero-length DMA and fn64 copied its PCM from `rdram`.
pub(crate) fn note_ai_admitted(rdram: &[u8], id: fn64_runtime::AiDmaId, start: usize, len: usize) {
    if armed() {
        with_census(|census| census.admitted(rdram, id, start..start + len));
    }
}

/// # Safety
/// `rdram` must be the process allocation that delivered the DMA's PCM.
pub(crate) unsafe fn note_ai_started(rdram: *const u8, id: fn64_runtime::AiDmaId) {
    if armed() && AUDIO_RDRAM_LEN.with(Cell::get) != 0 {
        // SAFETY: the caller's contract; the borrow ends with this call.
        let rdram = unsafe { ProcessRdram::new(rdram, AUDIO_RDRAM_LEN.with(Cell::get)) };
        with_census(|census| census.started(rdram.storage(), id));
    }
}

/// # Safety
/// `rdram` must be the process allocation that delivered the DMA's PCM.
pub(crate) unsafe fn note_ai_completed(rdram: *const u8, request: fn64_runtime::AiDmaRequest) {
    if armed() && AUDIO_RDRAM_LEN.with(Cell::get) != 0 {
        // SAFETY: the caller's contract; the borrow ends with this call.
        let rdram = unsafe { ProcessRdram::new(rdram, AUDIO_RDRAM_LEN.with(Cell::get)) };
        let start = request.dram_addr.offset() as usize;
        with_census(|census| census.completed(rdram.storage(), start..start + request.len as usize));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pi::write_raw_mmio_word;
    use crate::test_support::process_lifetime_rdram;
    use fn64_runtime::{AiDmaId, RspMemAddr, RspMemoryBank};

    const PCM: usize = 0x800;
    const LEN: usize = 0x40;

    #[test]
    fn a_silent_buffer_is_charged_to_the_last_stage_that_held_its_pcm() {
        let id = AiDmaId::new(1);
        let run = |rsp: &[(usize, usize)], rsp_value: u8, admitted_value: u8| {
            let mut rdram = vec![0u8; 0x1000];
            let mut census = Census::new();
            for &(start, end) in rsp {
                rdram[start..end].fill(rsp_value);
            }
            census.rsp_wrote(&rdram, rsp, true);
            rdram[PCM..PCM + LEN].fill(admitted_value);
            census.admitted(&rdram, id, PCM..PCM + LEN);
            let counts = census.counts;
            AudioStageCounts { rsp_audio_halfwords: 0, rsp_audio_nonzero_halfwords: 0, ..counts }
        };
        let none = AudioStageCounts::default();
        let full = [(PCM, PCM + LEN)];
        let half = [(PCM, PCM + LEN / 2)];
        let elsewhere = [(PCM + LEN, PCM + 2 * LEN)];

        assert_eq!(run(&full, 1, 1), AudioStageCounts { loud_rsp: 1, ..none });
        assert_eq!(run(&elsewhere, 1, 1), AudioStageCounts { loud_not_rsp: 1, ..none });
        assert_eq!(run(&full, 0, 0), AudioStageCounts { silent_rsp_zero: 1, ..none });
        assert_eq!(run(&full, 1, 0), AudioStageCounts { silent_rsp_overwritten: 1, ..none });
        assert_eq!(run(&half, 1, 0), AudioStageCounts { silent_rsp_overwritten: 1, ..none });
        assert_eq!(run(&half, 0, 0), AudioStageCounts { silent_rsp_partial: 1, ..none });
        assert_eq!(run(&elsewhere, 1, 0), AudioStageCounts { silent_not_rsp: 1, ..none });
    }

    #[test]
    fn ai_taking_a_buffer_consumes_its_rsp_provenance() {
        let mut rdram = vec![0u8; 0x1000];
        rdram[PCM..PCM + LEN].fill(1);
        let mut census = Census::new();
        census.rsp_wrote(&rdram, &[(PCM, PCM + LEN)], false);
        census.admitted(&rdram, AiDmaId::new(1), PCM..PCM + LEN);
        rdram[PCM..PCM + LEN].fill(0);
        census.admitted(&rdram, AiDmaId::new(2), PCM..PCM + LEN);

        assert_eq!(census.counts.loud_rsp, 1);
        assert_eq!(census.counts.silent_not_rsp, 1, "a replay is not a second RSP output");
        assert_eq!(census.counts.rsp_audio_halfwords, 0, "the task was not an audio task");
    }

    #[test]
    fn open_dma_records_are_bounded_and_drops_are_counted() {
        let rdram = vec![0u8; 0x1000];
        let mut census = Census::new();
        for id in 1..=MAX_PENDING as u64 + 3 {
            census.admitted(&rdram, AiDmaId::new(id), PCM..PCM + LEN);
        }
        assert_eq!(census.pending.len(), MAX_PENDING);
        assert_eq!(census.counts.dropped_dmas, 3);
    }

    #[test]
    fn rsp_writes_outside_physical_rdram_have_no_provenance() {
        let rdram = vec![1u8; DEFAULT_RDRAM_SIZE + 0x100];
        let mut census = Census::new();
        census.rsp_wrote(&rdram, &[(DEFAULT_RDRAM_SIZE, DEFAULT_RDRAM_SIZE + 0x100)], true);
        assert_eq!(census.counts.rsp_audio_nonzero_halfwords, 0x80);
    }

    struct NullBackend;
    impl fn64_audio::AudioBackend for NullBackend {
        fn create(&mut self, _: &fn64_audio::AudioConfig) -> Result<(), fn64_audio::AudioError> {
            Ok(())
        }
        fn queue_samples(&mut self, _: fn64_audio::GuestPcm16<'_>) -> Result<(), fn64_audio::AudioError> {
            Ok(())
        }
        fn frames_remaining(&self) -> Result<fn64_audio::HostFrameCount, fn64_audio::AudioError> {
            Ok(fn64_audio::HostFrameCount::ZERO)
        }
        fn set_frequency(&mut self, _: fn64_audio::GuestSampleRateHz) {}
    }

    /// A guest that drives SP and AI through raw MMIO, as under GuestKernel.
    fn boot() -> &'static mut [u8] {
        crate::teardown_and_reset_session();
        assert_eq!(audio_stage_counts(), None, "a new session starts disarmed");
        crate::load_rom_with_fixed_pi_latency(Vec::new(), 1);
        crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
        let rdram = process_lifetime_rdram();
        rdram.fill(0);
        crate::set_audio_backend(Box::new(NullBackend), rdram.len());
        // SAFETY: `process_lifetime_rdram` leaks the allocation.
        unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
        assert!(write_raw_mmio_word(0xA450_0010, 1_520));
        assert!(write_raw_mmio_word(0xA450_0008, 1));
        rdram
    }

    fn submit(start: usize) {
        assert!(write_raw_mmio_word(0xA450_0000, start as u32));
        assert!(write_raw_mmio_word(0xA450_0004, LEN as u32));
    }

    /// Raw-kick an audio task that DMAs `LEN` bytes of `sample` to `PCM`.
    fn kick_audio_task(sample: u16) {
        let mtc0 = |rt: u32, rd: u32| (0x10 << 26) | (0x04 << 21) | (rt << 16) | (rd << 11);
        let program = [
            0x2402_0000 | PCM as u32,
            mtc0(2, 1), // SP_DRAM_ADDR = PCM
            mtc0(0, 0), // SP_MEM_ADDR = DMEM[0]
            0x2403_0000 | (LEN as u32 - 1),
            mtc0(3, 3), // SP_WR_LEN
            0x0000_000d,
        ];
        let write = |bank, at, bytes: &[u8]| {
            crate::with_host(|host| {
                host.device_fabric
                    .rsp_memory_mut()
                    .write_bytes(RspMemAddr::from_parts(bank, at), bytes)
                    .unwrap();
            });
        };
        write(RspMemoryBank::Imem, 0, &program.map(u32::to_be_bytes).concat());
        write(RspMemoryBank::Dmem, 0, &sample.to_be_bytes().repeat(LEN / 2));
        write(
            RspMemoryBank::Dmem,
            fn64_runtime::OS_TASK_DMEM_OFFSET as u16,
            &fn64_runtime::M_AUDTASK.to_be_bytes(),
        );
        crate::pi::set_live_sp_pc(0);
        assert!(crate::pi::write_live_device_mmio(0xFFFF_FFFF_A404_0010, 1));
    }

    fn finish_next_dma() {
        let deadline = crate::with_host(|host| host.device_fabric.next_deadline().unwrap().get());
        crate::advance_virtual_time(deadline);
    }

    #[test]
    fn raw_rsp_kick_and_raw_ai_dma_reach_the_census() {
        for (sample, overwrite, expected) in [
            (0x0100, false, AudioStageCounts { loud_rsp: 1, ..Default::default() }),
            (0x0100, true, AudioStageCounts { silent_rsp_overwritten: 1, ..Default::default() }),
            (0, false, AudioStageCounts { silent_rsp_zero: 1, ..Default::default() }),
        ] {
            let rdram = boot();
            set_audio_stage_census_enabled(true);
            kick_audio_task(sample);
            if overwrite {
                rdram[PCM..PCM + LEN].fill(0);
            }
            submit(PCM);
            let halfwords = LEN as u64 / 2;
            let silent = expected.loud_rsp == 0;
            assert_eq!(
                audio_stage_counts(),
                Some(AudioStageCounts {
                    rsp_audio_halfwords: halfwords,
                    rsp_audio_nonzero_halfwords: if sample == 0 { 0 } else { halfwords },
                    silent_rechecked_at_start: u64::from(silent),
                    ..expected
                })
            );
            assert_eq!(crate::audio_output_stats().nonzero_samples == 0, silent);
        }
    }

    #[test]
    fn pcm_written_after_submission_is_seen_when_the_dma_starts_or_completes() {
        let rdram = boot();
        set_audio_stage_census_enabled(true);
        submit(PCM);
        submit(PCM + LEN);
        rdram[PCM + LEN] = 1; // while the second DMA is still queued
        finish_next_dma();
        let first = audio_stage_counts().unwrap();
        assert_eq!((first.silent_rechecked_at_start, first.filled_by_start), (2, 1));
        assert_eq!((first.silent_rechecked_at_complete, first.filled_by_complete), (1, 0));

        submit(PCM);
        finish_next_dma();
        rdram[PCM] = 1; // while the third DMA is active
        finish_next_dma();
        let last = audio_stage_counts().unwrap();
        assert_eq!((last.silent_rechecked_at_start, last.filled_by_start), (3, 1));
        assert_eq!((last.silent_rechecked_at_complete, last.filled_by_complete), (3, 2));
        assert_eq!((last.silent_not_rsp, last.dropped_dmas), (3, 0));
        assert_eq!(
            crate::audio_output_stats().nonzero_samples,
            0,
            "the score still sees only the PCM present at the AI_LEN write"
        );
    }

    #[test]
    fn arming_changes_no_device_state_or_output_count() {
        let run = |armed: bool| {
            let rdram = boot();
            set_audio_stage_census_enabled(armed);
            kick_audio_task(0x0100);
            submit(PCM);
            submit(PCM + LEN);
            rdram[PCM + LEN] = 1;
            finish_next_dma();
            finish_next_dma();
            assert_eq!(audio_stage_counts().is_some(), armed);
            (crate::device_evidence_snapshot(), crate::audio_output_stats(), rdram[..0x1000].to_vec())
        };
        assert_eq!(run(false), run(true));
    }

    #[test]
    fn rows_match_their_columns() {
        let counts = AudioStageCounts { dropped_dmas: 7, ..Default::default() };
        assert_eq!(counts.row().len(), AudioStageCounts::COLUMNS.len());
        assert_eq!(counts.row().last(), Some(&7));
        assert_eq!(AudioStageCounts::COLUMNS.last(), Some(&"dropped_dmas"));
    }
}
