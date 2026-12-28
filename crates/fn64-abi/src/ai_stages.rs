//! Opt-in census of where guest PCM becomes silent (#919).
//!
//! `AudioOutputStats` says how much of the PCM the guest handed to AI was
//! nonzero. This census says what happened to a silent buffer before that: did
//! the RSP write it, did the RSP write only zeros, or did something zero it
//! after the RSP wrote it. It also reads each silent buffer again when fn64
//! reports its DMA started and completed, because fn64 copies PCM once, at the
//! `AI_LEN` write, while hardware reads RDRAM throughout the DMA.
//!
//! The counts are leads, not causes. The census sees which memory the RSP
//! wrote, not what the bytes were for.
//!
//! Arming it with [`set_audio_stage_census_enabled`] changes no guest-visible
//! state. State is bounded: two bits per byte of physical RDRAM (2 MiB) and
//! at most [`MAX_PENDING`] DMA records. Only counts leave this module,
//! never samples or addresses.

use crate::HostState;
use fn64_runtime::rdram::DEFAULT_RDRAM_SIZE;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ops::Range;

/// The AI FIFO holds two DMAs; the slack covers a completion that the fabric
/// has retired but whose notification has not been delivered yet.
const MAX_PENDING: usize = 4;
const AI_DRAM_DOMAIN_LEN: usize = 0x0100_0000;
const AI_DRAM_DOMAIN_MASK: usize = AI_DRAM_DOMAIN_LEN - 1;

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
    /// Halfwords written to RDRAM by RSP runs whose DMEM named an audio
    /// `OSTask` when they started. This includes decoder and filter state, not
    /// only PCM. A run commits its writes after rspboot, at each poll it
    /// suspends in, and when it stops; memory written again counts again.
    rsp_audio_halfwords,
    /// Those holding a nonzero byte the RSP wrote, at that commit.
    rsp_audio_nonzero_halfwords,
    /// Buffers with a nonzero sample at the `AI_LEN` write, any part of which
    /// the RSP had written since AI last took that memory.
    loud_rsp,
    /// The same, with no part written by the RSP.
    loud_not_rsp,
    /// All-zero buffers the RSP wrote in full, with zeros only.
    silent_rsp_zero,
    /// All-zero buffers where the RSP had written a nonzero byte.
    silent_rsp_overwritten,
    /// All-zero buffers the RSP wrote in part, with zeros only.
    silent_rsp_partial,
    /// All-zero buffers the RSP had not written since AI last took that memory.
    silent_not_rsp,
    /// Silent buffers read again when fn64 reported their DMA started. A
    /// buffer is skipped when the registered allocation no longer covers it.
    silent_rechecked_at_start,
    /// Those with a nonzero sample by then.
    filled_by_start,
    /// The same, when fn64 reported their DMA completed.
    silent_rechecked_at_complete,
    /// Those with a nonzero sample by then.
    filled_by_complete,
    /// DMA records dropped because more than the FIFO can hold were open.
    dropped_dmas,
}

/// One bit per byte of physical RDRAM. SP DMA honours all 12 bits of its line
/// skip, so its writes need not cover whole 8-byte units.
struct ByteSet(Box<[u64]>);

impl ByteSet {
    fn new() -> Self {
        Self(vec![0; DEFAULT_RDRAM_SIZE.div_ceil(64)].into_boxed_slice())
    }

    fn get(&self, byte: usize) -> bool {
        self.0[byte / 64] >> (byte % 64) & 1 != 0
    }

    fn set(&mut self, byte: usize, value: bool) {
        let mask = 1 << (byte % 64);
        if value {
            self.0[byte / 64] |= mask;
        } else {
            self.0[byte / 64] &= !mask;
        }
    }
}

fn in_physical_rdram(bytes: &Range<usize>) -> Range<usize> {
    bytes.start.min(DEFAULT_RDRAM_SIZE)..bytes.end.min(DEFAULT_RDRAM_SIZE)
}

/// Split an AI DMA byte range into up to two contiguous 24-bit physical
/// address spans, matching the hardware AI counter wrapping modulo `2^24`.
fn wrapped_ai_spans(bytes: &Range<usize>) -> [Range<usize>; 2] {
    let start = bytes.start & AI_DRAM_DOMAIN_MASK;
    let len = bytes.len().min(AI_DRAM_DOMAIN_LEN);
    let first_len = len.min(AI_DRAM_DOMAIN_LEN - start);
    let second_len = len - first_len;
    [start..start + first_len, 0..second_len]
}

fn is_nonzero(bytes: &[u8]) -> bool {
    bytes.iter().any(|&byte| byte != 0)
}

struct PendingDma {
    id: fn64_runtime::AiDmaId,
    /// Compared with the registered base, never dereferenced.
    allocation: *const u8,
    bytes: Range<usize>,
    silent: bool,
}

impl PendingDma {
    /// Whether the buffer holds a nonzero sample now, or `None` when the
    /// registered allocation is not the one it was admitted from or does not
    /// cover the buffer's populated physical RDRAM spans.
    fn is_nonzero_now(&self, host: &HostState) -> Option<bool> {
        let base = host.runtime_rdram.cast_const();
        let populated_len = host.runtime_rdram_len.min(DEFAULT_RDRAM_SIZE);
        if base.is_null() || base != self.allocation || populated_len == 0 {
            return None;
        }
        let populated_spans = wrapped_ai_spans(&self.bytes).map(|span| in_physical_rdram(&span));
        if populated_spans
            .iter()
            .any(|span| !span.is_empty() && span.end > populated_len)
        {
            return None;
        }
        // SAFETY: `register_process_rdram` requires `base` to address
        // `runtime_rdram_len` live bytes, and every non-empty populated span
        // ends within `populated_len <= runtime_rdram_len`. Guest code is
        // suspended during device notifications. Reading through the pointer
        // forms no reference to RDRAM.
        Some(
            populated_spans
                .into_iter()
                .flatten()
                .any(|byte| unsafe { base.add(byte).read() } != 0),
        )
    }
}

struct Census {
    counts: AudioStageCounts,
    /// Bytes the RSP wrote since AI last took them.
    rsp_wrote: ByteSet,
    /// Of those, bytes that were nonzero when the RSP's writes were committed.
    rsp_nonzero: ByteSet,
    pending: VecDeque<PendingDma>,
}

impl Census {
    fn new() -> Self {
        Self {
            counts: AudioStageCounts::default(),
            rsp_wrote: ByteSet::new(),
            rsp_nonzero: ByteSet::new(),
            pending: VecDeque::with_capacity(MAX_PENDING),
        }
    }

    fn rsp_wrote(&mut self, rdram: &[u8], written: &[(usize, usize)], audio_task: bool) {
        for &(start, end) in written {
            for byte in in_physical_rdram(&(start..end)) {
                self.rsp_wrote.set(byte, true);
                self.rsp_nonzero.set(byte, rdram[byte] != 0);
            }
            if audio_task {
                for halfword in start / 2..end.div_ceil(2) {
                    let bytes = (halfword * 2).max(start)..(halfword * 2 + 2).min(end);
                    self.counts.rsp_audio_halfwords += 1;
                    self.counts.rsp_audio_nonzero_halfwords += u64::from(is_nonzero(&rdram[bytes]));
                }
            }
        }
    }

    fn admitted(&mut self, dma: PendingDma) {
        let (mut wrote, mut nonzero) = (0usize, 0usize);
        for span in wrapped_ai_spans(&dma.bytes) {
            for byte in in_physical_rdram(&span) {
                wrote += usize::from(self.rsp_wrote.get(byte));
                nonzero += usize::from(self.rsp_nonzero.get(byte));
                self.rsp_wrote.set(byte, false);
                self.rsp_nonzero.set(byte, false);
            }
        }
        let counts = &mut self.counts;
        *match (dma.silent, wrote) {
            (false, 0) => &mut counts.loud_not_rsp,
            (false, _) => &mut counts.loud_rsp,
            (true, 0) => &mut counts.silent_not_rsp,
            (true, _) if nonzero != 0 => &mut counts.silent_rsp_overwritten,
            (true, wrote) if wrote == dma.bytes.len() => &mut counts.silent_rsp_zero,
            (true, _) => &mut counts.silent_rsp_partial,
        } += 1;
        if self.pending.len() == MAX_PENDING {
            self.pending.pop_front();
            counts.dropped_dmas += 1;
        }
        self.pending.push_back(dma);
    }

    fn started(&mut self, host: &HostState, id: fn64_runtime::AiDmaId) {
        let Some(dma) = self.pending.iter().find(|dma| dma.id == id && dma.silent) else {
            return;
        };
        if let Some(nonzero) = dma.is_nonzero_now(host) {
            self.counts.silent_rechecked_at_start += 1;
            self.counts.filled_by_start += u64::from(nonzero);
        }
    }

    /// The completion notification carries no DMA id. AI completes in FIFO
    /// order, so the oldest record of this range is the one that finished.
    fn completed(&mut self, host: &HostState, bytes: Range<usize>) {
        let Some(at) = self.pending.iter().position(|dma| dma.bytes == bytes) else {
            return;
        };
        let dma = self.pending.remove(at).expect("position is in range");
        if !dma.silent {
            return;
        }
        if let Some(nonzero) = dma.is_nonzero_now(host) {
            self.counts.silent_rechecked_at_complete += 1;
            self.counts.filled_by_complete += u64::from(nonzero);
        }
    }
}

thread_local! {
    /// Read on every AI and RSP event, so the disarmed check is one load.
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

fn armed() -> bool {
    ARMED.with(Cell::get)
}

fn with_census(f: impl FnOnce(&mut Census)) {
    CENSUS.with(|cell| f(cell.borrow_mut().as_mut().expect("armed census has state")));
}

/// An RSP run committed the sorted, disjoint byte ranges `written`.
/// `audio_task` is what DMEM named when the run started, which the program may
/// have overwritten since.
pub(crate) fn note_rsp_writes(rdram: &[u8], written: &[(usize, usize)], audio_task: bool) {
    if armed() {
        with_census(|census| census.rsp_wrote(rdram, written, audio_task));
    }
}

/// AI accepted a nonzero-length DMA and fn64 copied its PCM from `allocation`.
pub(crate) fn note_ai_admitted(
    allocation: *const u8,
    id: fn64_runtime::AiDmaId,
    bytes: Range<usize>,
    silent: bool,
) {
    if armed() {
        with_census(|census| census.admitted(PendingDma { id, allocation, bytes, silent }));
    }
}

pub(crate) fn note_ai_started(host: &HostState, id: fn64_runtime::AiDmaId) {
    if armed() {
        with_census(|census| census.started(host, id));
    }
}

pub(crate) fn note_ai_completed(host: &HostState, request: fn64_runtime::AiDmaRequest) {
    if armed() {
        let start = request.dram_addr.offset() as usize;
        with_census(|census| census.completed(host, start..start + request.len as usize));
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

    fn admit(census: &mut Census, rdram: &[u8], id: u64, bytes: Range<usize>) {
        let silent = !is_nonzero(&rdram[bytes.clone()]);
        census.admitted(PendingDma {
            id: AiDmaId::new(id),
            allocation: rdram.as_ptr(),
            bytes,
            silent,
        });
    }

    #[test]
    fn a_silent_buffer_is_charged_to_the_last_stage_that_held_its_pcm() {
        let run = |rsp: &[(usize, usize)], rsp_value: u8, admitted_value: u8| {
            let mut rdram = vec![0u8; 0x1000];
            let mut census = Census::new();
            for &(start, end) in rsp {
                rdram[start..end].fill(rsp_value);
            }
            census.rsp_wrote(&rdram, rsp, true);
            rdram[PCM..PCM + LEN].fill(admitted_value);
            admit(&mut census, &rdram, 1, PCM..PCM + LEN);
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
        admit(&mut census, &rdram, 1, PCM..PCM + LEN);
        rdram[PCM..PCM + LEN].fill(0);
        admit(&mut census, &rdram, 2, PCM..PCM + LEN);

        assert_eq!(census.counts.loud_rsp, 1);
        assert_eq!(census.counts.silent_not_rsp, 1, "a replay is not a second RSP output");
        assert_eq!(census.counts.rsp_audio_halfwords, 0, "the task was not an audio task");
    }

    #[test]
    fn provenance_is_exact_to_the_byte() {
        let mut rdram = vec![0u8; 0x1000];
        rdram[8] = 1; // between the two lines the RSP writes
        let mut census = Census::new();
        census.rsp_wrote(&rdram, &[(0, 8), (9, 17)], true);
        assert_eq!(census.counts.rsp_audio_halfwords, 9, "halfwords 0..4 and 4..9");
        assert_eq!(census.counts.rsp_audio_nonzero_halfwords, 0, "the RSP did not write byte 8");
        rdram[8] = 0;
        admit(&mut census, &rdram, 1, 8..16);
        assert_eq!(census.counts.silent_rsp_partial, 1);
        admit(&mut census, &rdram, 2, 0..8);
        assert_eq!(census.counts.silent_rsp_zero, 1);
    }

    #[test]
    fn open_dma_records_are_bounded_and_drops_are_counted() {
        let rdram = vec![0u8; 0x1000];
        let mut census = Census::new();
        for id in 1..=MAX_PENDING as u64 + 3 {
            admit(&mut census, &rdram, id, PCM..PCM + LEN);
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

    fn submit_bytes(start: usize, len: usize) {
        assert!(write_raw_mmio_word(0xA450_0000, start as u32));
        assert!(write_raw_mmio_word(0xA450_0004, len as u32));
    }

    fn submit(start: usize) {
        submit_bytes(start, LEN);
    }

    const BREAK: u32 = 0x0000_000d;

    fn addiu(rt: u32, value: usize) -> u32 {
        0x2400_0000 | (rt << 16) | u32::try_from(value).unwrap()
    }

    fn mtc0(rt: u32, rd: u32) -> u32 {
        (0x10 << 26) | (0x04 << 21) | (rt << 16) | (rd << 11)
    }

    /// DMA `DMEM[0..]` to `PCM` with the `SP_WR_LEN` descriptor `length`.
    fn dma_to_pcm(length: u32) -> [u32; 6] {
        [
            addiu(2, PCM),
            mtc0(2, 1), // SP_DRAM_ADDR = PCM
            mtc0(0, 0), // SP_MEM_ADDR = DMEM[0]
            0x3c03_0000 | length >> 16,
            0x3463_0000 | length & 0xffff,
            mtc0(3, 3), // SP_WR_LEN
        ]
    }

    /// Overwrite the `OSTask` type word in DMEM.
    fn retype_task(task_type: u32) -> [u32; 2] {
        [addiu(4, task_type as usize), 0xac04_0fc0]
    }

    /// Raw-kick `program` with `DMEM[0..LEN]` full of `sample` and an
    /// `OSTask` of `task_type`.
    fn kick(program: &[u32], sample: u16, task_type: u32) {
        let write = |bank, at, bytes: &[u8]| {
            crate::with_host(|host| {
                host.device_fabric
                    .rsp_memory_mut()
                    .write_bytes(RspMemAddr::from_parts(bank, at), bytes)
                    .unwrap();
            });
        };
        let program: Vec<u8> = program.iter().flat_map(|word| word.to_be_bytes()).collect();
        write(RspMemoryBank::Imem, 0, &program);
        write(RspMemoryBank::Dmem, 0, &sample.to_be_bytes().repeat(LEN / 2));
        write(
            RspMemoryBank::Dmem,
            fn64_runtime::OS_TASK_DMEM_OFFSET as u16,
            &task_type.to_be_bytes(),
        );
        crate::pi::set_live_sp_pc(0);
        assert!(crate::pi::write_live_device_mmio(0xFFFF_FFFF_A404_0010, 1));
    }

    /// Raw-kick an audio task that DMAs `LEN` bytes of `sample` to `PCM`.
    fn kick_audio_task(sample: u16) {
        let program = [&dma_to_pcm(LEN as u32 - 1)[..], &[BREAK]].concat();
        kick(&program, sample, fn64_runtime::M_AUDTASK);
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
    fn a_strided_rsp_dma_leaves_the_bytes_it_skips_unattributed() {
        let rdram = boot();
        set_audio_stage_census_enabled(true);
        rdram[PCM..PCM + 0x20].fill(1);
        // Two 8-byte lines, 8 bytes apart: [0, 8) and [16, 24).
        let program = [&dma_to_pcm(0x0080_1007)[..], &[BREAK]].concat();
        kick(&program, 0, fn64_runtime::M_AUDTASK);
        let written: Vec<usize> = (0..0x20).filter(|&at| rdram[PCM + at] == 0).collect();
        assert_eq!(written, (0..8).chain(16..24).collect::<Vec<_>>());

        rdram[PCM + 8..PCM + 16].fill(0); // the CPU clears what the RSP skipped
        submit_bytes(PCM + 8, 16);
        assert_eq!(
            audio_stage_counts(),
            Some(AudioStageCounts {
                rsp_audio_halfwords: 8,
                silent_rsp_partial: 1,
                silent_rechecked_at_start: 1,
                ..Default::default()
            })
        );
    }

    #[test]
    fn a_polling_run_keeps_the_task_type_it_started_with() {
        const M_AUDTASK: u32 = fn64_runtime::M_AUDTASK;
        const OTHER: u32 = 0x3456;
        for (started_as, retyped_to, halfwords) in
            [(M_AUDTASK, OTHER, LEN as u64 / 2), (OTHER, M_AUDTASK, 0)]
        {
            let rdram = boot();
            set_audio_stage_census_enabled(true);
            let wait_for_sig0 = [
                0x4002_2000, // mfc0 $2, SP_STATUS
                0x3042_0080, // andi $2, $2, SIG0
                0x1040_fffd, // beq  $2, $0, the mfc0
                0,
            ];
            let program = [
                &retype_task(retyped_to)[..],
                &wait_for_sig0,
                &dma_to_pcm(LEN as u32 - 1),
                &[BREAK],
            ]
            .concat();
            kick(&program, 0x0100, started_as);
            assert!(crate::task_dispatch::lle_poll_pending());
            assert!(!is_nonzero(&rdram[PCM..PCM + LEN]), "the DMA is after the poll");

            assert!(crate::pi::write_live_device_mmio(
                0xFFFF_FFFF_A404_0010,
                fn64_runtime::SP_SET_YIELD
            ));
            let resume_at = crate::next_device_deadline().map_or(0, |at| at.max(crate::sim_time()));
            crate::advance_virtual_time(resume_at.max(crate::sim_time() + 1));
            assert!(!crate::task_dispatch::lle_poll_pending());
            submit(PCM);
            assert_eq!(
                audio_stage_counts(),
                Some(AudioStageCounts {
                    rsp_audio_halfwords: halfwords,
                    rsp_audio_nonzero_halfwords: halfwords,
                    loud_rsp: 1,
                    ..Default::default()
                }),
                "started as {started_as:#x}"
            );
        }
    }

    /// Set SIG2, then copy `SOURCE` to `PCM`, after about `2 * loops`
    /// instructions.
    fn copy_after_delay(loops: u32) -> Vec<u32> {
        [
            &[
                0x3c05_0000 | loops >> 16,
                0x34a5_0000 | loops & 0xffff,
                0x14a0_ffff, // bne $5, $0, itself
                0x24a5_ffff, // addiu $5, $5, -1
                addiu(6, 1 << 14), // SP_SET_SIG2
                mtc0(6, 4),
                addiu(2, SOURCE),
                mtc0(2, 1),
                mtc0(0, 0),
                addiu(3, LEN - 1),
                mtc0(3, 2), // SP_RD_LEN
            ][..],
            &dma_to_pcm(LEN as u32 - 1),
            &[BREAK],
        ]
        .concat()
    }

    const SOURCE: usize = 0x2000;

    /// Interleaving: the CPU kicks an audio task while the sample transfer
    /// that task reads is not on the PI bus yet. The transfer lands before the
    /// RSP reaches its read, so the task must see the new samples.
    #[test]
    fn an_audio_task_reads_samples_that_land_after_its_kick() {
        const FRESH: u8 = 0x5a;
        let rdram = boot();
        crate::load_rom_with_fixed_pi_latency(vec![FRESH; 0x100], 7_000);
        crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
        // SAFETY: `process_lifetime_rdram` leaks the allocation.
        unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
        rdram[SOURCE..SOURCE + LEN].fill(0x11);
        kick(&copy_after_delay(20_000), 0, fn64_runtime::M_AUDTASK);
        let kicked_at = crate::sim_time();
        crate::advance_virtual_time(kicked_at + 500);
        assert!(write_raw_mmio_word(0xA460_0000, SOURCE as u32));
        assert!(write_raw_mmio_word(0xA460_0004, 0x1000_0000));
        assert!(write_raw_mmio_word(0xA460_000C, LEN as u32 - 1));
        // One host advance over the whole task: resumes are deadlines of
        // their own, ordered with the transfer inside it.
        crate::advance_virtual_time(kicked_at + 200_000);
        assert!(!crate::task_dispatch::lle_poll_pending());
        assert!(matches!(
            crate::pi::live_sp_halt_wait(),
            fn64_runtime::SpHaltWait::Halted
        ));
        assert_eq!(rdram[PCM..PCM + LEN], [FRESH; LEN]);
    }

    /// Slicing hides nothing: the signal and the completion arrive when an
    /// uninterrupted run publishes them, however the clock is advanced.
    #[test]
    fn pacing_an_audio_task_does_not_move_its_signal_or_completion() {
        let run = |task_type: u32, step: u64| {
            let _rdram = boot();
            kick(&copy_after_delay(20_000), 0, task_type);
            let kicked_at = crate::sim_time();
            let mut signalled = None;
            while !matches!(
                crate::pi::live_sp_halt_wait(),
                fn64_runtime::SpHaltWait::Halted
            ) {
                let target = crate::next_device_deadline().expect("the task completes");
                crate::advance_virtual_time(target.min(crate::sim_time() + step));
                if crate::pi::live_sp_status() & (1 << 9) != 0 {
                    signalled.get_or_insert(crate::sim_time() - kicked_at);
                }
            }
            (signalled.expect("SIG2"), crate::sim_time() - kicked_at)
        };
        let atomic = run(0x3456, 1);
        assert!(atomic.0 < atomic.1);
        for step in [1, 100_000] {
            let paced = run(fn64_runtime::M_AUDTASK, step);
            assert!(
                paced.0.abs_diff(atomic.0) <= 16 && paced.1.abs_diff(atomic.1) <= 16,
                "{paced:?}, uninterrupted {atomic:?}"
            );
        }
    }

    #[test]
    fn rspboot_writes_reach_the_census() {
        const HEADER: usize = 0x40;
        const BOOT: usize = 0x1000;
        const UCODE: usize = 0x1100;
        let rdram = boot();
        crate::set_audio_task_lle_accuracy();
        set_audio_stage_census_enabled(true);
        let boot_program = [
            &[addiu(5, 0x0100), 0xac05_0000][..], // DMEM[0..4] = 0x0100
            &dma_to_pcm(LEN as u32 - 1),
            &[
                addiu(2, UCODE),
                mtc0(2, 1),
                addiu(3, 0x1080),
                mtc0(3, 0), // SP_MEM_ADDR = IMEM[0x80]
                addiu(4, 7),
                mtc0(4, 2),  // SP_RD_LEN
                0x0800_0020, // j 0x80
                0,
            ],
        ]
        .concat();
        let mut write_words = |at: usize, words: &[u32]| {
            for (index, word) in words.iter().enumerate() {
                rdram[at + index * 4..][..4].copy_from_slice(&word.to_ne_bytes());
            }
        };
        write_words(BOOT, &boot_program);
        write_words(UCODE, &[BREAK, 0]);
        write_words(HEADER, &[fn64_runtime::M_AUDTASK, 0, BOOT as u32, 0x80, UCODE as u32, 8]);

        let mut task = crate::test_support::ctx_with(0x8000_0000 + HEADER as u64, 0, 0);
        // SAFETY: `boot` registered this process-lifetime allocation.
        unsafe {
            crate::task_dispatch::osSpTaskLoad_recomp(rdram.as_mut_ptr(), &mut task);
            crate::task_dispatch::osSpTaskStartGo_recomp(rdram.as_mut_ptr(), &mut task);
        }
        submit(PCM);
        assert_eq!(
            audio_stage_counts(),
            Some(AudioStageCounts {
                rsp_audio_halfwords: LEN as u64 / 2,
                rsp_audio_nonzero_halfwords: 1,
                loud_rsp: 1,
                ..Default::default()
            })
        );
    }

    #[test]
    fn rechecks_read_only_the_registered_allocation() {
        let rdram = boot();
        set_audio_stage_census_enabled(true);
        submit(PCM);
        submit(PCM + LEN);
        assert_eq!(audio_stage_counts().unwrap().silent_rechecked_at_start, 1);

        // The audio bound is mutable and describes another contract.
        crate::set_audio_rdram_len(0);
        rdram[PCM + LEN] = 1;
        finish_next_dma();
        let counts = audio_stage_counts().unwrap();
        assert_eq!((counts.silent_rechecked_at_complete, counts.filled_by_complete), (1, 0));
        assert_eq!((counts.silent_rechecked_at_start, counts.filled_by_start), (2, 1));
        crate::set_audio_rdram_len(usize::MAX);
        finish_next_dma();
        let counts = audio_stage_counts().unwrap();
        assert_eq!((counts.silent_rechecked_at_complete, counts.filled_by_complete), (2, 1));
    }

    #[test]
    fn a_buffer_the_registered_allocation_does_not_cover_is_not_rechecked() {
        let rdram = boot();
        let other = process_lifetime_rdram();
        other.fill(1);
        let registered = (rdram.as_mut_ptr(), rdram.len());
        for (base, len, rechecked) in [
            (registered.0, PCM + LEN, 1),
            (registered.0, PCM + LEN - 1, 0),
            (other.as_mut_ptr(), other.len(), 0),
            (std::ptr::null_mut(), 0, 0),
        ] {
            let mut census = Census::new();
            census.admitted(PendingDma {
                id: AiDmaId::new(1),
                allocation: registered.0,
                bytes: PCM..PCM + LEN,
                silent: true,
            });
            crate::with_host(|host| {
                (host.runtime_rdram, host.runtime_rdram_len) = (base, len);
                census.started(host, AiDmaId::new(1));
                census.completed(host, PCM..PCM + LEN);
                (host.runtime_rdram, host.runtime_rdram_len) = registered;
            });
            assert_eq!(
                census.counts,
                AudioStageCounts {
                    silent_not_rsp: 1,
                    silent_rechecked_at_start: rechecked,
                    silent_rechecked_at_complete: rechecked,
                    ..Default::default()
                }
            );
            assert!(census.pending.is_empty());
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

    #[test]
    fn ai_stage_census_wraps_24bit_provenance_and_caps_oversized_host_backing() {
        crate::teardown_and_reset_session();
        crate::load_rom_with_fixed_pi_latency(Vec::new(), 1);
        crate::configure_tv_type(fn64_runtime::TvType::Ntsc);

        let rdram =
            crate::test_support::process_lifetime_rdram_with_len(DEFAULT_RDRAM_SIZE + 0x100);
        rdram[..DEFAULT_RDRAM_SIZE].fill(0);
        rdram[DEFAULT_RDRAM_SIZE..].fill(0x55);
        crate::set_audio_backend(Box::new(NullBackend), rdram.len());
        // SAFETY: `process_lifetime_rdram_with_len` leaks the allocation.
        unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
        assert!(write_raw_mmio_word(0xA450_0010, 1_520));
        assert!(write_raw_mmio_word(0xA450_0008, 1));

        // Part 1: wrapped 0x00FF_FFF8 + 16 tracks RSP provenance in wrapped
        // low RDRAM [0..8) and rechecks wrapped [0..8) on start/completion.
        set_audio_stage_census_enabled(true);
        {
            let mut view = fn64_runtime::RdramViewMut::from_storage(rdram);
            view.write_u16(fn64_runtime::RdramAddr::from_offset(0), 0x1234);
        }
        note_rsp_writes(rdram, &[(0, 8)], true);
        submit_bytes(0x00FF_FFF8, 16);
        finish_next_dma();
        let loud_counts = audio_stage_counts().unwrap();
        assert_eq!(
            (loud_counts.loud_rsp, loud_counts.loud_not_rsp),
            (1, 0),
            "wrapped 0x00FF_FFF8 + 16 must attribute low-RDRAM [0..8) RSP writes to loud_rsp"
        );

        // Silent wrapped DMA admitted while [0..8) is zero, then filled while
        // queued in slot 1: start and completion rechecks must see the fill.
        set_audio_stage_census_enabled(true);
        rdram[..8].fill(0);
        submit_bytes(PCM, 16);
        submit_bytes(0x00FF_FFF8, 16);
        {
            let mut view = fn64_runtime::RdramViewMut::from_storage(rdram);
            view.write_u16(fn64_runtime::RdramAddr::from_offset(0), 0x2345);
        }
        finish_next_dma();
        finish_next_dma();
        let wrapped_recheck = audio_stage_counts().unwrap();
        assert_eq!(
            (
                wrapped_recheck.silent_not_rsp,
                wrapped_recheck.silent_rechecked_at_start,
                wrapped_recheck.filled_by_start,
                wrapped_recheck.silent_rechecked_at_complete,
                wrapped_recheck.filled_by_complete,
            ),
            (2, 2, 1, 2, 1),
            "wrapped 0x00FF_FFF8 + 16 must recheck wrapped [0..8) on start and completion"
        );

        // Part 2: oversized host backing past 8 MiB (0x55 sentinel at 0x0080_0000..)
        // must not cause 0x0080_0000 + 8 (or 0x007F_FFF8 + 16) to falsely count as filled.
        set_audio_stage_census_enabled(true);
        submit_bytes(DEFAULT_RDRAM_SIZE, 8);
        finish_next_dma();
        let unpop_counts = audio_stage_counts().unwrap();
        assert_eq!(
            (
                unpop_counts.silent_not_rsp,
                unpop_counts.silent_rechecked_at_start,
                unpop_counts.filled_by_start,
                unpop_counts.silent_rechecked_at_complete,
                unpop_counts.filled_by_complete,
            ),
            (1, 1, 0, 1, 0),
            "0x0080_0000 + 8 must ignore oversized host backing past 8 MiB"
        );

        set_audio_stage_census_enabled(true);
        submit_bytes(DEFAULT_RDRAM_SIZE - 8, 16);
        finish_next_dma();
        let edge_counts = audio_stage_counts().unwrap();
        assert_eq!(
            (
                edge_counts.silent_not_rsp,
                edge_counts.silent_rechecked_at_start,
                edge_counts.filled_by_start,
                edge_counts.silent_rechecked_at_complete,
                edge_counts.filled_by_complete,
            ),
            (1, 1, 0, 1, 0),
            "0x007F_FFF8 + 16 must clamp rechecks to 8 MiB and ignore host backing"
        );

        // Allocation validation still skips rechecks when the registered
        // allocation does not cover the wrapped low-RDRAM span [0..8).
        let mut truncated = Census::new();
        truncated.admitted(PendingDma {
            id: AiDmaId::new(1),
            allocation: rdram.as_ptr(),
            bytes: 0x00FF_FFF8..0x0100_0008,
            silent: true,
        });
        crate::with_host(|host| {
            let saved = (host.runtime_rdram, host.runtime_rdram_len);
            (host.runtime_rdram, host.runtime_rdram_len) = (rdram.as_mut_ptr(), 4);
            truncated.started(host, AiDmaId::new(1));
            truncated.completed(host, 0x00FF_FFF8..0x0100_0008);
            (host.runtime_rdram, host.runtime_rdram_len) = saved;
        });
        assert_eq!(
            (
                truncated.counts.silent_rechecked_at_start,
                truncated.counts.silent_rechecked_at_complete,
            ),
            (0, 0),
            "truncated allocation shorter than wrapped [0..8) must skip rechecks"
        );
    }
}
