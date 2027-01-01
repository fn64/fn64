use super::*;
#[cfg(test)]
use crate::task_dispatch::AUDIO_OUTPUT_STATS;

const AI_MIN_DAC_RATE: u32 = 132;
const AI_MAX_DAC_RATE: u32 = 16_384;
const AI_MAX_BIT_RATE: u32 = 16;
const AI_CONTROL_REG: u64 = 0xA450_0008;
const AI_CONTROL_DMA_ON: u32 = 1;

fn rounded_ai_dac_divisor(vi_clock: u32, frequency: u32) -> Option<u32> {
    if frequency == 0 {
        return None;
    }
    let numerator = u64::from(vi_clock) + u64::from(frequency) / 2;
    u32::try_from(numerator / u64::from(frequency)).ok()
}

pub(crate) fn initialize_ai_control() {
    assert!(
        crate::pi::write_raw_mmio_word(AI_CONTROL_REG, AI_CONTROL_DMA_ON),
        "osInitialize_recomp: authoritative AI_CONTROL register is unmapped"
    );
}

/// `osAiSetFrequency(u32 frequency) -> s32` -- configures the audio DAC
/// sample rate and returns the integer playback rate, or -1 if the divisor
/// falls outside fn64's bounded 132..=16384 admission. The device-owned exact
/// `VI_CLOCK / (DACRATE + 1)` period is forwarded to any registered
/// `AudioBackend`; the integer return remains guest ABI metadata (the host
/// stream itself is opened by the shell/harness at startup and keeps its
/// negotiated device rate). The s32 return is
/// load-bearing: the only decomp caller (heap.c:966) assigns it to
/// `aiSamplingFrequency` and then DIVIDES by it (heap.c:1002), so a
/// stale/zero $v0 divides by garbage.
///
/// The public AI register contract requires both DACRATE and BITRATE:
/// `dac_rate = round(osViClock/freq)`, with exact integer arithmetic, and the
/// serial bit-clock divider is `min(dac_rate / 66, 16)`. The registers encode
/// each divider minus one. `osViClock` is selected from the public
/// NTSC/PAL/MPAL clock constants by the IPL television type. Single u32 arg
/// in $a0=r4, return $v0=r2.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osAiSetFrequency_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osAiSetFrequency_recomp", || {
        let ctx = unsafe { &mut *ctx };
        let freq = ctx.r4 as u32;

        let vi_clock = crate::vi_clock_hz();
        let dac_rate = rounded_ai_dac_divisor(vi_clock, freq);
        ctx.r2 = if !dac_rate.is_some_and(|rate| (AI_MIN_DAC_RATE..=AI_MAX_DAC_RATE).contains(&rate)) {
            -1i32 as u32 as u64
        } else {
            let dac_rate = dac_rate.expect("validated AI divisor");
            let true_rate = vi_clock / dac_rate;
            let bit_rate = (dac_rate / 66).min(AI_MAX_BIT_RATE);
            if let Err(error) = crate::pi::set_live_ai_rates(dac_rate - 1, bit_rate - 1) {
                crate::guest_crash::raise_guest_fault(
                    "osAiSetFrequency_recomp",
                    format!("osAiSetFrequency_recomp: {error}"),
                );
            }
            AI_FREQUENCY.with(|cell| cell.set(freq));
            true_rate as u64
        };
    })
}

thread_local! {
    static AI_FREQUENCY: Cell<u32> = const { Cell::new(0) };
    static AI_STATUS_READS: Cell<u64> = const { Cell::new(0) };
    static AI_STATUS_BUSY_RETURNS: Cell<u64> = const { Cell::new(0) };
    static AI_LENGTH_READS: Cell<u64> = const { Cell::new(0) };
    static AI_LENGTH_LAST: Cell<u32> = const { Cell::new(0) };
    /// Compatibility backing for RCP registers not yet owned by
    /// `DeviceFabric`. AI and DPC never consult this state: their raw and
    /// libultra paths share the fabric's typed transactions.
    pub(crate) static MMIO: RefCell<fn64_runtime::MmioSpace> = RefCell::new(fn64_runtime::MmioSpace::new());
}

pub(crate) fn reset_for_session() {
    AI_FREQUENCY.with(|cell| cell.set(0));
    AI_STATUS_READS.with(|cell| cell.set(0));
    AI_STATUS_BUSY_RETURNS.with(|cell| cell.set(0));
    AI_LENGTH_READS.with(|cell| cell.set(0));
    AI_LENGTH_LAST.with(|cell| cell.set(0));
    MMIO.with(|cell| *cell.borrow_mut() = fn64_runtime::MmioSpace::new());
}

/// Write every modeled MMIO register's current value into `rdram`'s real
/// bytes, so a subsequent RAW guest load (not going through any
/// `osXxx_recomp` shim) observes it. Exposed for a harness
/// (`examples/wm2000-boot`) to call right after allocating a
/// `Rdram::new_with_mmio`-sized buffer and before/between coroutine resumes
/// -- see `fn64_runtime::mmio::MmioSpace::sync_into_rdram`'s doc comment
/// for exactly when this needs to be called (after any host mutation of
/// the model, e.g. right after this file's own `osAiSetNextBuffer_recomp`).
///
/// # Safety
/// `rdram` must point to a buffer of at least
/// `fn64_runtime::RDRAM_MMIO_WINDOW_END` bytes (i.e. allocated via
/// `Rdram::new_with_mmio`, not plain `Rdram::new`/a bare `Vec::new`).
pub unsafe fn sync_mmio_into_rdram(rdram: *mut u8) {
    MMIO.with(|cell| unsafe { cell.borrow_mut().sync_into_rdram(rdram) });
    unsafe { crate::pi::sync_live_ai_dpc_mmio_into_rdram(rdram) };
}

/// `osAiGetStatus() -> u32` -- no arguments; real hardware `AI_STATUS`
/// register read (`AI_STATUS_BUSY`/`AI_STATUS_FULL` bits, public libultra
/// manual's AI Manager section). The authoritative `DeviceFabric` owns the
/// two-slot DMA FIFO and control latch, so this shim and a raw register load
/// return the same nonmutating status snapshot.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osAiGetStatus_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osAiGetStatus_recomp", || {
        let ctx = unsafe { &mut *ctx };
        let status = crate::pi::live_ai_status();
        AI_STATUS_READS.with(|cell| cell.set(cell.get() + 1));
        if status & fn64_runtime::AI_STATUS_BUSY != 0 {
            AI_STATUS_BUSY_RETURNS.with(|cell| cell.set(cell.get() + 1));
        }
        ctx.r2 = status as u64;
    })
}

pub fn ai_status_stats() -> (u64, u64) {
    (
        AI_STATUS_READS.with(Cell::get),
        AI_STATUS_BUSY_RETURNS.with(Cell::get),
    )
}

/// `osAiGetLength() -> u32` -- no arguments; real hardware `AI_LEN` register
/// read (bytes remaining in the current/last DMA, counting DOWN as the DAC
/// drains). The authoritative `DeviceFabric` derives this only from guest
/// cycles and the active DMA deadline. Host playback telemetry and prebuffer
/// depth never manufacture guest-visible device work.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osAiGetLength_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osAiGetLength_recomp", || {
        let ctx = unsafe { &mut *ctx };
        let len = crate::pi::live_ai_length();
        AI_LENGTH_READS.with(|cell| cell.set(cell.get() + 1));
        AI_LENGTH_LAST.with(|cell| cell.set(len));
        ctx.r2 = len as u64;
    })
}

pub fn ai_length_stats() -> (u64, u32) {
    (
        AI_LENGTH_READS.with(Cell::get),
        AI_LENGTH_LAST.with(Cell::get),
    )
}

/// `osAiSetNextBuffer(void *buf, u32 size) -> s32` -- `buf`=`ctx->r4` (an
/// rdram-relative vram pointer to the finished interleaved stereo PCM),
/// `size`=`ctx->r5` (bytes). Real hardware effect: latches the DMA
/// source/length and starts the transfer; per the public libultra manual,
/// returns 0 on success or
/// a negative error code if a DMA is already in progress and the queue is
/// full. The authoritative `DeviceFabric` owns the timed two-slot FIFO, so an
/// accepted request returns 0 and a request made while both slots are occupied
/// returns -1 without mutating the latched DRAM address.
///
/// The public `rcp.h` AI-control definition makes bit 0 the DMA enable. This
/// shim repeats the public enable transition through the same typed MMIO path
/// before it latches DRAM/LEN (`osInitialize` establishes the initial enable for
/// raw DRAM/LEN writers); FIFO-full rejection returns -1 side-effect-free, while
/// `(size & 0x0003_FFF8) == 0` enters an available FIFO slot with zero host PCM.
///
/// This is also the one correct host-output boundary. A live OoT `M_AUDTASK`
/// has `OSTask.output_buff == 0`/`output_buff_size == 0`; its `A_SAVEBUFF`
/// commands write PCM to buffers selected inside the command list, and the CPU
/// later names the completed buffer here. Routing `OSTask.output_buff` from the
/// RSP dispatch therefore queued zero samples forever. Delivering this exact
/// AI DMA range to `AudioBackend` follows the public AI contract and covers
/// every producer without parsing game-specific audio commands.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osAiSetNextBuffer_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osAiSetNextBuffer_recomp", || {
        let ctx = unsafe { &mut *ctx };
        let buf_addr = RdramAddr::from_gpr(ctx.r4).offset();
        let size = ctx.r5 as u32;
        if crate::pi::live_ai_status() & fn64_runtime::AI_STATUS_FULL != 0 {
            ctx.r2 = u64::MAX;
            return;
        }
        // Public libultra `osAiSetNextBuffer` workaround (`hdwrBugFlag`):
        // HostKernel tracks its own software workaround flag independently of
        // `DeviceFabric`'s hardware `ai_dma_address_carry` latch. When the
        // prior accepted nonzero managed buffer ended on an 8 KiB (`0x2000`)
        // boundary, pre-subtract 0x2000 (mod 24-bit AI address domain) before
        // programming `AI_DRAM_ADDR` so hardware's delayed +0x2000 carry
        // restores `buf_addr`. Masked-zero calls (`(size & AI_LEN_MASK) == 0`)
        // perform no RDRAM transfer and neither consume nor mutate the
        // software flag, matching hardware's masked-zero FIFO behavior.
        let masked_len = size & fn64_runtime::AI_LEN_MASK;
        let bug_flag = with_host(|host| host.ai_next_buffer_bug_flag);
        let programmed_addr = if masked_len != 0 && bug_flag {
            buf_addr.wrapping_sub(fn64_runtime::AI_DMA_CARRY_PAGE_BYTES)
                & fn64_runtime::AI_DRAM_ADDR_MASK
        } else {
            buf_addr
        };
        assert!(
            crate::pi::write_raw_mmio_word(AI_CONTROL_REG, AI_CONTROL_DMA_ON),
            "osAiSetNextBuffer_recomp: authoritative AI_CONTROL register is unmapped"
        );
        let accepted = match unsafe { crate::pi::submit_live_ai_dma(rdram, programmed_addr, size) }
        {
            Ok(()) => true,
            Err(DeviceFault::AiFull) => false,
            Err(error) => crate::guest_crash::raise_guest_fault(
                "osAiSetNextBuffer_recomp",
                format!("osAiSetNextBuffer_recomp: {error}"),
            ),
        };
        if !accepted {
            ctx.r2 = u64::MAX;
            return;
        }
        if masked_len != 0 {
            let next_bug_flag = (buf_addr & fn64_runtime::AI_DRAM_ADDR_MASK)
                .wrapping_add(masked_len)
                & fn64_runtime::AI_DMA_CARRY_PAGE_MASK
                == 0;
            with_host(|host| host.ai_next_buffer_bug_flag = next_bug_flag);
        }
        ctx.r2 = 0;
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;

    fn configure_ntsc() {
        crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
    }

    #[test]
    fn os_ai_set_frequency_stores_value() {
        configure_ntsc();
        let mut ctx = ctx_zeroed();
        ctx.r4 = 48000;
        unsafe { osAiSetFrequency_recomp(std::ptr::null_mut(), &mut ctx as *mut _) };
        assert_eq!(AI_FREQUENCY.with(|c| c.get()), 48000);
    }

    #[test]
    fn os_ai_set_next_buffer_stays_busy_until_guest_cycle_completion() {
        configure_ntsc();

        let mut set_ctx = ctx_zeroed();
        set_ctx.r4 = 0xFFFF_FFFF_8010_0000; // buf, a plausible vram address
        set_ctx.r5 = 0x100; // size
        unsafe { osAiSetNextBuffer_recomp(std::ptr::null_mut(), &mut set_ctx as *mut _) };
        assert_eq!(set_ctx.r2, 0, "osAiSetNextBuffer reports success");

        let mut status_ctx = ctx_zeroed();
        unsafe { osAiGetStatus_recomp(std::ptr::null_mut(), &mut status_ctx as *mut _) };
        assert_eq!(
            status_ctx.r2 as u32 & fn64_runtime::AI_STATUS_BUSY,
            fn64_runtime::AI_STATUS_BUSY,
            "first status read after a submit observes busy"
        );

        let mut second_ctx = ctx_zeroed();
        unsafe { osAiGetStatus_recomp(std::ptr::null_mut(), &mut second_ctx as *mut _) };
        assert_ne!(
            second_ctx.r2 as u32 & fn64_runtime::AI_STATUS_BUSY,
            0,
            "status reads do not fabricate DMA completion"
        );
        let deadline = with_host(|host| host.device_fabric.next_deadline().unwrap().get());
        crate::advance_virtual_time(deadline);
        let mut completed_ctx = ctx_zeroed();
        unsafe { osAiGetStatus_recomp(std::ptr::null_mut(), &mut completed_ctx as *mut _) };
        assert_eq!(completed_ctx.r2 as u32, fn64_runtime::AI_STATUS_ENABLED);
    }

    #[test]
    fn os_ai_get_length_reports_latched_length() {
        configure_ntsc();

        let mut set_ctx = ctx_zeroed();
        set_ctx.r4 = 0xFFFF_FFFF_8010_0000;
        set_ctx.r5 = 0x40;
        unsafe { osAiSetNextBuffer_recomp(std::ptr::null_mut(), &mut set_ctx as *mut _) };

        let mut ctx = ctx_zeroed();
        unsafe { osAiGetLength_recomp(std::ptr::null_mut(), &mut ctx as *mut _) };
        assert_eq!(ctx.r2, 0x40);
    }

    #[test]
    fn live_ai_fifo_drains_before_event_delivery_and_raises_mi() {
        crate::load_rom_with_fixed_pi_latency(vec![0; 0x100], 1);
        configure_ntsc();
        crate::pi::set_mi_interrupt_mask(fn64_runtime::InterruptSource::Ai.bit());
        let queue = RdramAddr::from_offset(0x300);
        with_executor(|exec| {
            exec.create_mesg_queue(queue, 2);
            exec.set_event_mesg(6, queue, 0xA1);
        });

        let mut frequency = ctx_zeroed();
        frequency.r4 = 32_000;
        unsafe { osAiSetFrequency_recomp(std::ptr::null_mut(), &mut frequency) };
        assert_eq!(frequency.r2, 32_006);

        let mut first = ctx_zeroed();
        first.r4 = 0xFFFF_FFFF_8000_1000;
        first.r5 = 0x80;
        unsafe { osAiSetNextBuffer_recomp(std::ptr::null_mut(), &mut first) };
        let mut second = ctx_zeroed();
        second.r4 = 0xFFFF_FFFF_8000_2000;
        second.r5 = 0x80;
        unsafe { osAiSetNextBuffer_recomp(std::ptr::null_mut(), &mut second) };
        let mut full = ctx_zeroed();
        full.r4 = 0xFFFF_FFFF_8000_3000;
        full.r5 = 0x80;
        unsafe { osAiSetNextBuffer_recomp(std::ptr::null_mut(), &mut full) };
        assert_eq!(full.r2, u64::MAX);
        assert_eq!(
            with_host(|host| host.device_fabric.snapshot().ai_dram_addr.offset()),
            0x2000,
            "a rejected libultra submit must not replace the accepted next-buffer latch"
        );
        assert_eq!(
            crate::pi::live_ai_status(),
            fn64_runtime::AI_STATUS_ENABLED
                | fn64_runtime::AI_STATUS_BUSY
                | fn64_runtime::AI_STATUS_FULL
                | 1
        );

        let first_deadline = with_host(|host| host.device_fabric.next_deadline().unwrap().get());
        crate::advance_virtual_time(first_deadline - 1);
        assert!(crate::pi::live_ai_length() > 0);
        assert_eq!(
            with_executor(|exec| exec.recv_mesg(99, queue, false)),
            fn64_runtime::RecvMesgOutcome::WouldBlock
        );

        crate::advance_virtual_time(first_deadline);
        assert!(crate::pi::cpu_interrupt_pending());
        assert_eq!(
            crate::pi::live_ai_status(),
            fn64_runtime::AI_STATUS_ENABLED | fn64_runtime::AI_STATUS_BUSY
        );
        assert_eq!(
            with_executor(|exec| exec.recv_mesg(99, queue, false)),
            fn64_runtime::RecvMesgOutcome::Delivered(0xA1)
        );
        crate::pi::clear_device_interrupt(fn64_runtime::InterruptSource::Ai);

        let second_deadline = with_host(|host| host.device_fabric.next_deadline().unwrap().get());
        crate::advance_virtual_time(second_deadline);
        // The FINAL buffer's completion interrupts and delivers too.
        //
        // This previously asserted no interrupt and `WouldBlock`, citing a
        // "documented FULL edge". rcp.h documents no such edge -- it defines
        // `AI_STATUS_FIFO_FULL` as a status bit (`ultra64/rcp.h:576`) and says
        // nothing about what RAISES the interrupt -- only that a WRITE to
        // `AI_STATUS_REG` clears it (`ultra64/rcp.h:570`). The libultra
        // contract supplies the positive rule: `osAiSetNextBuffer` refuses
        // only on a full FIFO, so a single-buffered guest must still be woken
        // by its one completion.
        //
        // The old expectation IS the bug in guest-visible form: a guest that
        // enqueues one buffer and blocks on OS_EVENT_AI got `WouldBlock`
        // forever.
        assert!(
            crate::pi::cpu_interrupt_pending(),
            "the final AI buffer's completion must raise MI"
        );
        assert_eq!(crate::pi::live_ai_status(), fn64_runtime::AI_STATUS_ENABLED);
        assert_eq!(
            with_executor(|exec| exec.recv_mesg(99, queue, false)),
            fn64_runtime::RecvMesgOutcome::Delivered(0xA1)
        );
    }

    #[test]
    fn raw_and_libultra_ai_submissions_share_one_future_state() {
        fn reset() {
            crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
            crate::load_rom_with_fixed_pi_latency(Vec::new(), 1);
        }

        reset();
        assert!(crate::pi::write_raw_mmio_word(
            AI_CONTROL_REG,
            AI_CONTROL_DMA_ON
        ));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0010, 1_520));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0014, 15));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0000, 0x2_000));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0004, 0x80));
        let raw = crate::device_evidence_snapshot();

        reset();
        let mut frequency = ctx_with(32_000, 0, 0);
        unsafe { osAiSetFrequency_recomp(std::ptr::null_mut(), &mut frequency) };
        let mut submit = ctx_with(0xFFFF_FFFF_8000_2000, 0x80, 0);
        unsafe { osAiSetNextBuffer_recomp(std::ptr::null_mut(), &mut submit) };
        let managed = crate::device_evidence_snapshot();

        assert_eq!(frequency.r2, 32_006);
        assert_eq!(submit.r2, 0);
        assert_eq!(managed.guest.ai_bitrate, 15);
        assert_eq!(managed, raw);
    }

    #[test]
    fn control_off_raw_and_libultra_submissions_share_the_enable_transition() {
        fn reset() {
            crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
            crate::load_rom_with_fixed_pi_latency(Vec::new(), 1);
            assert!(crate::pi::write_raw_mmio_word(AI_CONTROL_REG, 0));
            assert_eq!(
                with_host(|host| host.device_fabric.snapshot().ai_control),
                0
            );
        }

        reset();
        assert!(crate::pi::write_raw_mmio_word(
            AI_CONTROL_REG,
            AI_CONTROL_DMA_ON
        ));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0000, 0x2_000));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0004, 0x80));
        let raw = crate::device_evidence_snapshot();

        reset();
        let mut submit = ctx_with(0xFFFF_FFFF_8000_2000, 0x80, 0);
        unsafe { osAiSetNextBuffer_recomp(std::ptr::null_mut(), &mut submit) };
        let managed = crate::device_evidence_snapshot();

        assert_eq!(submit.r2, 0);
        assert_eq!(managed.guest.ai_control, AI_CONTROL_DMA_ON);
        assert_eq!(managed, raw);
    }

    #[test]
    fn os_initialize_enables_wm2000_style_raw_dram_len_submission() {
        configure_ntsc();
        unsafe {
            crate::system::osInitialize_recomp(std::ptr::null_mut(), &mut ctx_zeroed());
        }
        let mut frequency = ctx_with(28_800, 0, 0);
        unsafe { osAiSetFrequency_recomp(std::ptr::null_mut(), &mut frequency) };

        assert!(crate::pi::write_raw_mmio_word(0xA450_0000, 0x2_000));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0004, 0x8a0));
        assert_eq!(
            crate::pi::live_ai_status()
                & (fn64_runtime::AI_STATUS_ENABLED | fn64_runtime::AI_STATUS_BUSY),
            fn64_runtime::AI_STATUS_ENABLED | fn64_runtime::AI_STATUS_BUSY
        );
        assert_eq!(crate::pi::live_ai_length(), 0x8a0);
    }

    #[test]
    fn sync_mmio_into_rdram_backs_a_raw_guest_ai_status_load() {
        configure_ntsc();
        let mut set_ctx = ctx_zeroed();
        set_ctx.r4 = 0xFFFF_FFFF_8010_0000;
        set_ctx.r5 = 0x40;
        unsafe { osAiSetNextBuffer_recomp(std::ptr::null_mut(), &mut set_ctx as *mut _) };

        let mut buf = vec![0u8; fn64_runtime::RDRAM_MMIO_WINDOW_END as usize];
        unsafe { sync_mmio_into_rdram(buf.as_mut_ptr()) };

        // The exact real address docs/BOOT-NOTES-WM2000.md's LLDB backtrace
        // named: a raw guest lw at AI_STATUS (0xA450000C).
        let ai_status = RdramAddr::from_gpr(0xA450_000C);
        let o = ai_status.offset() as usize;
        let raw = i32::from_ne_bytes(buf[o..o + 4].try_into().unwrap());
        assert_eq!(
            raw as u32 & fn64_runtime::AI_STATUS_BUSY,
            fn64_runtime::AI_STATUS_BUSY
        );
    }

    /// Fail-against-bug: OoT's live audio OSTask has zero
    /// `output_buff`/`output_buff_size`; aspMain's `A_SAVEBUFF` commands choose
    /// the PCM destinations, and the CPU later submits the completed range to
    /// AI through `osAiSetNextBuffer`. Routing the OSTask fields queued an
    /// empty slice forever. This exact zero-field task shape must not reach the
    /// backend, while the subsequent AI DMA must preserve sample/channel order.
    #[test]
    fn os_ai_set_next_buffer_routes_live_pcm_to_the_registered_audio_backend() {
        use std::sync::{Arc, Mutex};

        /// A cpal-less fake `AudioBackend` -- proves the seam really
        /// reaches a registered `dyn AudioBackend` (not just that
        /// `AUDIO_UCODE_FN` was called), mirroring
        /// `render_backend_dyn_dispatch_reaches_the_registered_reference_backend`'s
        /// shape for the gfx seam. Not `fn64_audio::CpalBackend` itself --
        /// a real audio device isn't guaranteed in a test/CI sandbox.
        struct CountingBackend {
            ready: bool,
            samples_seen: Arc<Mutex<Vec<i16>>>,
            dma_events: Arc<Mutex<Vec<(&'static str, fn64_runtime::AiDmaId)>>>,
        }
        impl AudioBackend for CountingBackend {
            fn create(
                &mut self,
                _cfg: &fn64_audio::AudioConfig,
            ) -> Result<(), fn64_audio::AudioError> {
                self.ready = true;
                Ok(())
            }
            fn queue_samples(
                &mut self,
                pcm: fn64_audio::GuestPcm16<'_>,
            ) -> Result<(), fn64_audio::AudioError> {
                if !self.ready {
                    return Err(fn64_audio::AudioError::NotReady("create() not called"));
                }
                self.samples_seen
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .extend_from_slice(pcm.samples());
                Ok(())
            }
            fn frames_remaining(
                &self,
            ) -> Result<fn64_audio::HostFrameCount, fn64_audio::AudioError> {
                Ok(fn64_audio::HostFrameCount::new(
                    (self
                        .samples_seen
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .len()
                        / 2) as u64,
                ))
            }
            fn queue_dma(
                &mut self,
                id: fn64_runtime::AiDmaId,
                pcm: fn64_audio::GuestPcm16<'_>,
            ) -> Result<(), fn64_audio::AudioError> {
                self.queue_samples(pcm)?;
                self.dma_events
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(("queued", id));
                Ok(())
            }
            fn notify_dma_started(
                &mut self,
                start: fn64_runtime::AiDmaStart,
            ) -> Result<(), fn64_audio::AudioError> {
                self.dma_events
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(("started", start.id));
                Ok(())
            }
            fn set_frequency(&mut self, _sample_rate_hz: fn64_audio::GuestSampleRateHz) {}
        }

        const RDRAM_LEN: usize = 4096;
        configure_ntsc();
        let mut rdram = vec![0u8; RDRAM_LEN];
        const HEADER_OFF: usize = 0x40;
        const AI_BUF_OFF: usize = 0x800; // arbitrary in-bounds output buffer
        const EXPECTED: [i16; 8] = [-1000, 1000, -500, 500, -250, 250, -125, 125];
        rdram[HEADER_OFF..HEADER_OFF + 4].copy_from_slice(&fn64_runtime::M_AUDTASK.to_ne_bytes());
        // output_buff/output_buff_size remain zero, matching the captured live
        // task at rdram+0x120c90. Seed PCM in fn64's native-word backing order.
        for (index, sample) in EXPECTED.iter().enumerate() {
            let physical = (AI_BUF_OFF + index * 2) ^ 2;
            rdram[physical..physical + 2].copy_from_slice(&sample.to_ne_bytes());
        }

        let samples_seen = Arc::new(Mutex::new(Vec::new()));
        let dma_events = Arc::new(Mutex::new(Vec::new()));
        let mut backend = CountingBackend {
            ready: false,
            samples_seen: Arc::clone(&samples_seen),
            dma_events: Arc::clone(&dma_events),
        };
        backend
            .create(&fn64_audio::AudioConfig::new(32000, 2))
            .unwrap();
        set_audio_backend(Box::new(backend), RDRAM_LEN);

        let mut ctx = ctx_zeroed();
        ctx.r4 = 0x8000_0000 + HEADER_OFF as u64;
        unsafe { osSpTaskYielded_recomp(rdram.as_mut_ptr(), &mut ctx as *mut _) };

        assert!(
            samples_seen.lock().unwrap().is_empty(),
            "zero-sized OSTask output fields are not the AI PCM boundary"
        );

        AUDIO_OUTPUT_STATS.with(|cell| cell.set(AudioOutputStats::new()));
        let mut ai_ctx = ctx_zeroed();
        ai_ctx.r4 = 0x8000_0000 + AI_BUF_OFF as u64;
        ai_ctx.r5 = (EXPECTED.len() * 2) as u64;
        unsafe { osAiSetNextBuffer_recomp(rdram.as_mut_ptr(), &mut ai_ctx as *mut _) };

        assert_eq!(
            *samples_seen.lock().unwrap(),
            EXPECTED,
            "AI delivery must preserve the guest's interleaved sample order"
        );
        let dma_events = dma_events.lock().unwrap();
        assert_eq!(dma_events.len(), 2);
        assert_eq!(dma_events[0].0, "queued");
        assert_eq!(dma_events[1].0, "started");
        assert_eq!(dma_events[0].1, dma_events[1].1);
        assert_eq!(
            last_audio_error(),
            None,
            "the registered backend accepted the real AI range"
        );
        assert_eq!(
            audio_output_stats(),
            AudioOutputStats {
                ai_buffers: 1,
                backend_buffers: 1,
                samples: EXPECTED.len() as u64,
                nonzero_samples: EXPECTED.len() as u64,
                min: Some(-1000),
                max: Some(1000),
            }
        );
    }

    /// This is the complete live audio path, not three isolated seam tests:
    /// an admitted audio IMEM image writes PCM through SP DMA, the interpreter
    /// commits those bytes to process RDRAM, and the CPU's later AI submission
    /// delivers those exact samples to the registered host backend.
    #[test]
    fn rsp_audio_lle_output_reaches_the_ai_backend_as_pcm() {
        use std::sync::{Arc, Mutex};

        struct CaptureBackend(Arc<Mutex<Vec<i16>>>);

        impl AudioBackend for CaptureBackend {
            fn create(
                &mut self,
                _cfg: &fn64_audio::AudioConfig,
            ) -> Result<(), fn64_audio::AudioError> {
                Ok(())
            }

            fn queue_samples(
                &mut self,
                pcm: fn64_audio::GuestPcm16<'_>,
            ) -> Result<(), fn64_audio::AudioError> {
                self.0
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .extend_from_slice(pcm.samples());
                Ok(())
            }

            fn frames_remaining(
                &self,
            ) -> Result<fn64_audio::HostFrameCount, fn64_audio::AudioError> {
                Ok(fn64_audio::HostFrameCount::ZERO)
            }

            fn set_frequency(&mut self, _sample_rate_hz: fn64_audio::GuestSampleRateHz) {}
        }

        const HEADER: usize = 0x40;
        const PCM: usize = 0x800;
        const IMAGE: usize = 0x1000;
        const RDRAM_LEN: usize = IMAGE + fn64_runtime::RSP_MEMORY_BANK_SIZE;
        let mtc0 = |rt: u32, rd: u32| (0x10 << 26) | (0x04 << 21) | (rt << 16) | (rd << 11);

        crate::load_rom(Vec::new());
        configure_ntsc();
        set_audio_task_lle_accuracy();
        let mut rdram = vec![0u8; RDRAM_LEN];
        for (field, value) in [
            (0x00, fn64_runtime::M_AUDTASK),
            (0x08, IMAGE as u32),
            (0x0c, fn64_runtime::RSP_MEMORY_BANK_SIZE as u32),
            (0x10, IMAGE as u32),
            (0x14, fn64_runtime::RSP_MEMORY_BANK_SIZE as u32),
        ] {
            rdram[HEADER + field..HEADER + field + 4].copy_from_slice(&value.to_ne_bytes());
        }
        // Store two nonzero signed samples in DMEM, then DMA eight bytes to
        // the future AI buffer. The remaining two samples stay zero.
        for (index, word) in [
            0x3c01_1234, // lui   $1, 0x1234
            0x3421_fedc, // ori   $1, $1, 0xfedc
            0xac01_0000, // sw    $1, 0($0)
            0x2402_0000 | PCM as u32,
            mtc0(2, 1), // SP_DRAM_ADDR = PCM
            mtc0(0, 0), // SP_MEM_ADDR = DMEM[0]
            0x2403_0007,
            mtc0(3, 3), // SP_WR_LEN = 7, committing eight bytes
            0x0000_000d,
        ]
        .into_iter()
        .enumerate()
        {
            let offset = IMAGE + index * 4;
            rdram[offset..offset + 4].copy_from_slice(&word.to_ne_bytes());
        }

        let captured = Arc::new(Mutex::new(Vec::new()));
        let mut backend = CaptureBackend(Arc::clone(&captured));
        backend
            .create(&fn64_audio::AudioConfig::new(32_000, 2))
            .unwrap();
        set_audio_backend(Box::new(backend), rdram.len());
        with_host(|host| {
            host.runtime_rdram = rdram.as_mut_ptr();
            host.runtime_rdram_len = rdram.len();
        });

        crate::set_audio_stage_census_enabled(true);
        let mut task = ctx_zeroed();
        task.r4 = 0x8000_0000 + HEADER as u64;
        unsafe {
            crate::task_dispatch::osSpTaskLoad_recomp(rdram.as_mut_ptr(), &mut task);
            crate::task_dispatch::osSpTaskStartGo_recomp(rdram.as_mut_ptr(), &mut task);
        }
        let view = fn64_runtime::RdramView::from_storage(&rdram);
        assert_eq!(view.read_u16(RdramAddr::from_offset(PCM as u32)), 0x1234);
        assert_eq!(
            view.read_u16(RdramAddr::from_offset(PCM as u32 + 2)),
            0xfedc
        );

        let mut ai = ctx_zeroed();
        ai.r4 = 0x8000_0000 + PCM as u64;
        ai.r5 = 8;
        unsafe { osAiSetNextBuffer_recomp(rdram.as_mut_ptr(), &mut ai) };
        assert_eq!(ai.r2, 0);
        assert_eq!(
            *captured.lock().unwrap_or_else(|error| error.into_inner()),
            [0x1234, -292, 0, 0],
            "host PCM must be the exact samples written by the live RSP image"
        );
        assert_eq!(
            crate::audio_stage_counts(),
            Some(crate::AudioStageCounts {
                rsp_audio_halfwords: 4,
                rsp_audio_nonzero_halfwords: 2,
                loud_rsp: 1,
                ..Default::default()
            }),
            "the stage census sees the shim path as an audio task feeding AI"
        );
    }

    /// osAiSetFrequency must write the true DAC playback rate to $v0
    /// (aisetfreq.c: osViClock / dacRate), or -1 for an unusably-low rate.
    /// Fails against the bug (never writes r2): stale $v0 survives.
    #[test]
    fn os_ai_set_frequency_returns_true_dac_rate_in_v0() {
        configure_ntsc();
        // 32000 Hz: dacRate = round(48681812/32000) = round(1521.3) = 1521;
        // true rate = 48681812 / 1521 = 32006. Distinct from the input.
        assert_eq!(crate::ai_rate_hz(), None, "AI_DACRATE resets to 0: no rate programmed yet");
        let mut ctx = ctx_zeroed();
        ctx.r4 = 32000;
        ctx.r2 = 0xBADD_C0DE; // stale $v0 the bug would leave in place.
        unsafe { osAiSetFrequency_recomp(std::ptr::null_mut(), &mut ctx as *mut _) };
        assert_eq!(ctx.r2, 32006, "true DAC rate 48681812/1521");
        assert_eq!(crate::ai_rate_hz(), Some(32006), "the programmed rate reads back as the shim returned it");
        let snapshot = with_host(|host| host.device_fabric.snapshot());
        assert_eq!(snapshot.ai_dacrate, 1_520);
        assert_eq!(snapshot.ai_bitrate, 15);

        for (frequency, reason) in [
            (0, "zero frequency has no divisor"),
            (1, "divisor exceeds the encoded 16384 maximum"),
            (400_000, "divisor is below the public 132 minimum"),
        ] {
            let mut invalid = ctx_with(frequency, 0, 0);
            unsafe { osAiSetFrequency_recomp(std::ptr::null_mut(), &mut invalid) };
            assert_eq!(invalid.r2, -1i32 as u32 as u64, "{reason}");
            assert_eq!(
                with_host(|host| host.device_fabric.snapshot()),
                snapshot,
                "invalid frequency must not mutate public AI registers"
            );
            assert_eq!(AI_FREQUENCY.with(Cell::get), 32_000);
        }

        assert_eq!(rounded_ai_dac_divisor(263, 2), Some(AI_MIN_DAC_RATE));
        assert_eq!(rounded_ai_dac_divisor(262, 2), Some(AI_MIN_DAC_RATE - 1));
        assert_eq!(rounded_ai_dac_divisor(32_767, 2), Some(AI_MAX_DAC_RATE));
        assert_eq!(rounded_ai_dac_divisor(32_769, 2), Some(AI_MAX_DAC_RATE + 1));
    }

    #[test]
    fn os_ai_set_frequency_integer_rounding_avoids_internal_f32_boundary_drift() {
        configure_ntsc();
        let mut ctx = ctx_with(5_834, 0, 0);
        unsafe { osAiSetFrequency_recomp(std::ptr::null_mut(), &mut ctx) };

        assert_eq!(rounded_ai_dac_divisor(48_681_812, 5_834), Some(8_344));
        assert_eq!(
            (48_681_812_f32 / 5_834_f32 + 0.5) as u32,
            8_345,
            "internal regression witness for the removed f32 implementation"
        );
        assert_eq!(ctx.r2, 5_834);
        assert_eq!(
            with_host(|host| host.device_fabric.snapshot().ai_dacrate),
            8_343
        );
    }

    #[test]
    fn os_ai_set_frequency_applies_while_ai_fifo_is_busy() {
        configure_ntsc();
        let mut initial = ctx_with(32_000, 0, 0);
        unsafe { osAiSetFrequency_recomp(std::ptr::null_mut(), &mut initial) };
        let mut submit = ctx_with(0xFFFF_FFFF_8000_2000, 0x80, 0);
        unsafe { osAiSetNextBuffer_recomp(std::ptr::null_mut(), &mut submit) };
        assert_eq!(submit.r2, 0);
        let before = crate::device_evidence_snapshot();
        assert_ne!(before.guest.ai_status & fn64_runtime::AI_STATUS_BUSY, 0);

        let mut changed = ctx_with(96_000, 0, 0);
        unsafe { osAiSetFrequency_recomp(std::ptr::null_mut(), &mut changed) };
        let after = crate::device_evidence_snapshot();

        assert_eq!(changed.r2, 96_019);
        assert_eq!(after.guest.ai_dacrate, 506);
        assert_eq!(after.guest.ai_bitrate, 6);
        assert_ne!(after.guest.ai_status & fn64_runtime::AI_STATUS_BUSY, 0);
        assert_eq!(after.guest.ai_length, before.guest.ai_length);
        assert!(
            after.current_ai.unwrap().deadline < before.current_ai.unwrap().deadline,
            "the higher live DAC rate must retime the occupied FIFO slot"
        );
    }

    #[test]
    fn os_ai_set_frequency_uses_the_ipl_selected_video_clock() {
        crate::configure_tv_type(fn64_runtime::TvType::Pal);
        let mut pal = ctx_with(32_000, 0, 0);
        unsafe { osAiSetFrequency_recomp(std::ptr::null_mut(), &mut pal) };
        assert_eq!(pal.r2, 31_995);
        assert_eq!(
            with_host(|host| host.device_fabric.snapshot().ai_dacrate),
            1_551
        );

        crate::configure_tv_type(fn64_runtime::TvType::Mpal);
        let mut mpal = ctx_with(32_000, 0, 0);
        unsafe { osAiSetFrequency_recomp(std::ptr::null_mut(), &mut mpal) };
        assert_eq!(mpal.r2, 31_992);
        assert_eq!(
            with_host(|host| host.device_fabric.snapshot().ai_dacrate),
            1_519
        );

        crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
    }

    /// A successful osAiSetFrequency must forward the exact device period to
    /// the registered backend's producer-side resample ratio, and a failed
    /// one (-1) must not. The whole-Hz compatibility callback must not become
    /// the live authority.
    #[test]
    fn os_ai_set_frequency_forwards_exact_period_to_backend() {
        use std::sync::{Arc, Mutex};

        struct RateRecorder {
            whole_rates: Arc<Mutex<Vec<u32>>>,
            periods: Arc<Mutex<Vec<(u32, u32)>>>,
        }
        impl AudioBackend for RateRecorder {
            fn create(
                &mut self,
                _cfg: &fn64_audio::AudioConfig,
            ) -> Result<(), fn64_audio::AudioError> {
                Ok(())
            }
            fn queue_samples(
                &mut self,
                _pcm: fn64_audio::GuestPcm16<'_>,
            ) -> Result<(), fn64_audio::AudioError> {
                Ok(())
            }
            fn frames_remaining(
                &self,
            ) -> Result<fn64_audio::HostFrameCount, fn64_audio::AudioError> {
                Ok(fn64_audio::HostFrameCount::ZERO)
            }
            fn set_frequency(&mut self, sample_rate_hz: fn64_audio::GuestSampleRateHz) {
                self.whole_rates
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(sample_rate_hz.get());
            }
            fn set_sample_period(&mut self, period: fn64_runtime::device::AiSamplePeriod) {
                self.periods
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push((period.video_clock_hz(), period.dacrate_plus_one()));
            }
        }

        configure_ntsc();
        let whole_rates = Arc::new(Mutex::new(Vec::new()));
        let periods = Arc::new(Mutex::new(Vec::new()));
        crate::set_audio_backend(
            Box::new(RateRecorder {
                whole_rates: Arc::clone(&whole_rates),
                periods: Arc::clone(&periods),
            }),
            4096,
        );

        let mut ctx = ctx_with(32_000, 0, 0);
        unsafe { osAiSetFrequency_recomp(std::ptr::null_mut(), &mut ctx as *mut _) };
        let mut ctx = ctx_with(400_000, 0, 0); // -1 path: must NOT forward
        unsafe { osAiSetFrequency_recomp(std::ptr::null_mut(), &mut ctx as *mut _) };

        assert_eq!(
            *periods.lock().unwrap_or_else(|error| error.into_inner()),
            vec![(48_681_812, 1_521)],
            "exactly one forward, carrying the physical rational"
        );
        assert!(
            whole_rates
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_empty(),
            "the live backend must not receive the truncated compatibility rate"
        );
    }

    /// With a live backend but no active hardware DMA, AI_LEN is zero. Neither
    /// the backend's current-buffer telemetry nor its host prebuffer can
    /// manufacture guest-visible device work.
    #[test]
    fn os_ai_get_length_reports_drain_aware_guest_bytes() {
        struct RingBackend {
            dma_bytes: u32,
        }
        impl AudioBackend for RingBackend {
            fn create(
                &mut self,
                _cfg: &fn64_audio::AudioConfig,
            ) -> Result<(), fn64_audio::AudioError> {
                Ok(())
            }
            fn queue_samples(
                &mut self,
                _pcm: fn64_audio::GuestPcm16<'_>,
            ) -> Result<(), fn64_audio::AudioError> {
                Ok(())
            }
            fn frames_remaining(
                &self,
            ) -> Result<fn64_audio::HostFrameCount, fn64_audio::AudioError> {
                Ok(fn64_audio::HostFrameCount::new(4800))
            }
            fn set_frequency(&mut self, _sample_rate_hz: fn64_audio::GuestSampleRateHz) {}
            fn stream_rate_hz(&self) -> Option<fn64_audio::HostSampleRateHz> {
                Some(fn64_audio::HostSampleRateHz::new(48_000))
            }
            fn current_dma_bytes_remaining(&self) -> Option<fn64_audio::GuestDmaByteCount> {
                Some(fn64_audio::GuestDmaByteCount::new(self.dma_bytes))
            }
        }

        crate::set_audio_backend(Box::new(RingBackend { dma_bytes: 1536 }), 4096);
        let mut ctx = ctx_zeroed();
        unsafe { osAiGetLength_recomp(std::ptr::null_mut(), &mut ctx as *mut _) };
        assert_eq!(ctx.r2, 0, "idle AI_LEN is owned by the device fabric");
    }

    #[test]
    fn os_ai_set_next_buffer_masked_zero_uses_fifo_without_delivering_pcm_and_rejects_when_full() {
        use std::sync::{Arc, Mutex};

        struct StrictCountingBackend {
            samples_seen: Arc<Mutex<Vec<i16>>>,
            dma_events: Arc<Mutex<Vec<(&'static str, fn64_runtime::AiDmaId)>>>,
        }
        impl AudioBackend for StrictCountingBackend {
            fn create(
                &mut self,
                _cfg: &fn64_audio::AudioConfig,
            ) -> Result<(), fn64_audio::AudioError> {
                Ok(())
            }
            fn queue_samples(
                &mut self,
                pcm: fn64_audio::GuestPcm16<'_>,
            ) -> Result<(), fn64_audio::AudioError> {
                self.samples_seen
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .extend_from_slice(pcm.samples());
                Ok(())
            }
            fn frames_remaining(
                &self,
            ) -> Result<fn64_audio::HostFrameCount, fn64_audio::AudioError> {
                Ok(fn64_audio::HostFrameCount::ZERO)
            }
            fn queue_dma(
                &mut self,
                id: fn64_runtime::AiDmaId,
                pcm: fn64_audio::GuestPcm16<'_>,
            ) -> Result<(), fn64_audio::AudioError> {
                self.queue_samples(pcm)?;
                self.dma_events
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(("queued", id));
                Ok(())
            }
            fn notify_dma_started(
                &mut self,
                start: fn64_runtime::AiDmaStart,
            ) -> Result<(), fn64_audio::AudioError> {
                let mut events = self
                    .dma_events
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                assert!(
                    events
                        .iter()
                        .any(|&(kind, id)| kind == "queued" && id == start.id),
                    "active AI DMA {} started without a queued host payload",
                    start.id.get()
                );
                events.push(("started", start.id));
                Ok(())
            }
            fn set_frequency(&mut self, _sample_rate_hz: fn64_audio::GuestSampleRateHz) {}
        }

        const RDRAM_LEN: usize = 4096;
        crate::load_rom_with_fixed_pi_latency(Vec::new(), 1);
        configure_ntsc();
        crate::pi::set_mi_interrupt_mask(fn64_runtime::InterruptSource::Ai.bit());

        let rdram = vec![0x5Au8; RDRAM_LEN].leak();
        unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
        let samples_seen = Arc::new(Mutex::new(Vec::new()));
        let dma_events = Arc::new(Mutex::new(Vec::new()));
        set_audio_backend(
            Box::new(StrictCountingBackend {
                samples_seen: Arc::clone(&samples_seen),
                dma_events: Arc::clone(&dma_events),
            }),
            RDRAM_LEN,
        );
        AUDIO_OUTPUT_STATS.with(|cell| cell.set(AudioOutputStats::new()));

        let mut frequency = ctx_with(32_000, 0, 0);
        unsafe { osAiSetFrequency_recomp(rdram.as_mut_ptr(), &mut frequency) };
        assert_eq!(frequency.r2, 32_006);

        // Available empty FIFO: size == 0 succeeds, occupies slot 0, asserts
        // MI_INTR_AI immediately, and delivers zero PCM bytes to AudioBackend.
        let mut first_zero = ctx_with(0xFFFF_FFFF_8000_0400, 0, 0);
        unsafe { osAiSetNextBuffer_recomp(rdram.as_mut_ptr(), &mut first_zero) };
        assert_eq!(first_zero.r2, 0);
        assert!(crate::pi::cpu_interrupt_pending());
        assert_eq!(
            crate::pi::live_ai_status(),
            fn64_runtime::AI_STATUS_ENABLED | fn64_runtime::AI_STATUS_BUSY
        );
        assert_eq!(crate::pi::live_ai_length(), 0);
        assert!(samples_seen.lock().unwrap().is_empty());
        assert!(dma_events.lock().unwrap().is_empty());
        assert_eq!(audio_output_stats(), AudioOutputStats::new());

        crate::pi::clear_device_interrupt(fn64_runtime::InterruptSource::Ai);
        assert!(!crate::pi::cpu_interrupt_pending());

        // Available second slot: size == 4 masks to 0, asserts FULL without
        // aborting slot 0, and delivers zero PCM bytes to AudioBackend.
        let mut second_sub8 = ctx_with(0xFFFF_FFFF_8000_0800, 4, 0);
        unsafe { osAiSetNextBuffer_recomp(rdram.as_mut_ptr(), &mut second_sub8) };
        assert_eq!(second_sub8.r2, 0);
        assert!(!crate::pi::cpu_interrupt_pending());
        assert_eq!(
            crate::pi::live_ai_status(),
            fn64_runtime::AI_STATUS_ENABLED
                | fn64_runtime::AI_STATUS_BUSY
                | fn64_runtime::AI_STATUS_FULL
                | 1
        );
        assert_eq!(
            with_host(|host| host.device_fabric.snapshot().ai_dram_addr.offset()),
            0x0800
        );

        // Full FIFO: both size == 0 and size == 4 return -1 without mutating
        // AI_DRAM_ADDR or contacting AudioBackend.
        for rejected_size in [0u64, 4] {
            let mut full = ctx_with(0xFFFF_FFFF_8000_0c00, rejected_size, 0);
            unsafe { osAiSetNextBuffer_recomp(rdram.as_mut_ptr(), &mut full) };
            assert_eq!(full.r2, u64::MAX);
            assert_eq!(
                with_host(|host| host.device_fabric.snapshot().ai_dram_addr.offset()),
                0x0800
            );
        }

        // Slot 0 retires -> slot 1 promotes and asserts MI_INTR_AI without
        // violating AudioBackend's queued-before-started invariant.
        let first_deadline = with_host(|host| host.device_fabric.next_deadline().unwrap().get());
        crate::advance_virtual_time(first_deadline);
        assert!(crate::pi::cpu_interrupt_pending());
        assert_eq!(
            crate::pi::live_ai_status(),
            fn64_runtime::AI_STATUS_ENABLED | fn64_runtime::AI_STATUS_BUSY
        );
        crate::pi::clear_device_interrupt(fn64_runtime::InterruptSource::Ai);

        let second_deadline = with_host(|host| host.device_fabric.next_deadline().unwrap().get());
        crate::advance_virtual_time(second_deadline);
        assert_eq!(crate::pi::live_ai_status(), fn64_runtime::AI_STATUS_ENABLED);
        assert!(!crate::pi::cpu_interrupt_pending());
        assert!(samples_seen.lock().unwrap().is_empty());
        assert!(dma_events.lock().unwrap().is_empty());
        assert_eq!(audio_output_stats(), AudioOutputStats::new());

        // Masked-zero queued behind a real 16-byte PCM buffer delivers only the
        // real buffer's 8 samples and promotes/retires cleanly afterward.
        for (index, sample) in [100i16, -100, 200, -200, 300, -300, 400, -400]
            .into_iter()
            .enumerate()
        {
            let physical = (0x200 + index * 2) ^ 2;
            rdram[physical..physical + 2].copy_from_slice(&sample.to_ne_bytes());
        }
        let mut real_buf = ctx_with(0xFFFF_FFFF_8000_0200, 16, 0);
        unsafe { osAiSetNextBuffer_recomp(rdram.as_mut_ptr(), &mut real_buf) };
        assert_eq!(real_buf.r2, 0);
        let mut trailing_zero = ctx_with(0xFFFF_FFFF_8000_0600, 4, 0);
        unsafe { osAiSetNextBuffer_recomp(rdram.as_mut_ptr(), &mut trailing_zero) };
        assert_eq!(trailing_zero.r2, 0);
        assert_eq!(samples_seen.lock().unwrap().len(), 8);
        assert_eq!(dma_events.lock().unwrap().len(), 2);

        let real_deadline = with_host(|host| host.device_fabric.next_deadline().unwrap().get());
        crate::advance_virtual_time(real_deadline);
        assert!(crate::pi::cpu_interrupt_pending());
        crate::pi::clear_device_interrupt(fn64_runtime::InterruptSource::Ai);

        let trailing_deadline =
            with_host(|host| host.device_fabric.next_deadline().unwrap().get());
        crate::advance_virtual_time(trailing_deadline);
        assert_eq!(crate::pi::live_ai_status(), fn64_runtime::AI_STATUS_ENABLED);
        assert!(!crate::pi::cpu_interrupt_pending());
        assert_eq!(samples_seen.lock().unwrap().len(), 8);
        assert_eq!(dma_events.lock().unwrap().len(), 2);

        // Register a HostKernel OS_EVENT_AI queue to verify masked-zero-only
        // submissions raise MI_INTR_AI on the device fabric without posting a
        // HostKernel OS_EVENT_AI completion message.
        let ai_queue = RdramAddr::from_offset(0x380);
        with_executor(|exec| {
            exec.create_mesg_queue(ai_queue, 4);
            exec.set_event_mesg(6, ai_queue, 0xA1);
        });
        let mut zero_only = ctx_with(0xFFFF_FFFF_8000_0700, 0, 0);
        unsafe { osAiSetNextBuffer_recomp(rdram.as_mut_ptr(), &mut zero_only) };
        assert_eq!(zero_only.r2, 0);
        assert!(crate::pi::cpu_interrupt_pending());
        assert_eq!(
            with_executor(|exec| exec.recv_mesg(99, ai_queue, false)),
            fn64_runtime::RecvMesgOutcome::WouldBlock,
            "masked-zero admission must raise MI_INTR_AI without synthesizing OS_EVENT_AI"
        );
        crate::pi::clear_device_interrupt(fn64_runtime::InterruptSource::Ai);
        let zero_only_deadline =
            with_host(|host| host.device_fabric.next_deadline().unwrap().get());
        crate::advance_virtual_time(zero_only_deadline);
        assert_eq!(
            with_executor(|exec| exec.recv_mesg(99, ai_queue, false)),
            fn64_runtime::RecvMesgOutcome::WouldBlock,
            "retiring a lone masked-zero slot must not post OS_EVENT_AI"
        );

        // Raw sequence `CONTROL=1 -> LEN=0 -> LEN=16 -> CONTROL=0` must allow
        // disabling CONTROL while slot 0 is zero-length, promote the queued
        // nonzero buffer dormant on the sample tick, and emit exactly one
        // matching host start notification when CONTROL is re-enabled.
        assert!(crate::pi::write_raw_mmio_word(AI_CONTROL_REG, AI_CONTROL_DMA_ON));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0000, 0x200));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0004, 0));
        assert!(crate::pi::cpu_interrupt_pending());
        crate::pi::clear_device_interrupt(fn64_runtime::InterruptSource::Ai);
        assert!(crate::pi::write_raw_mmio_word(0xA450_0000, 0x200));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0004, 16));
        let queued_events_before_disable = dma_events.lock().unwrap().clone();
        assert_eq!(
            queued_events_before_disable.len(),
            3,
            "queued nonzero buffer should emit only a queued event while behind slot 0"
        );
        let queued_id = queued_events_before_disable[2].1;
        assert_eq!(queued_events_before_disable[2].0, "queued");

        assert!(crate::pi::write_raw_mmio_word(AI_CONTROL_REG, 0));
        let disable_zero_deadline =
            with_host(|host| host.device_fabric.next_deadline().unwrap().get());
        crate::advance_virtual_time(disable_zero_deadline);
        assert!(crate::pi::cpu_interrupt_pending());
        assert_eq!(crate::pi::live_ai_status(), fn64_runtime::AI_STATUS_BUSY);
        assert_eq!(
            dma_events.lock().unwrap().len(),
            3,
            "dormant promotion with CONTROL=0 must not notify AudioBackend of start"
        );
        crate::pi::clear_device_interrupt(fn64_runtime::InterruptSource::Ai);

        assert!(crate::pi::write_raw_mmio_word(AI_CONTROL_REG, AI_CONTROL_DMA_ON));
        {
            let events = dma_events.lock().unwrap();
            assert_eq!(
                events.len(),
                4,
                "re-enabling CONTROL must emit exactly one matching start notification"
            );
            assert_eq!(events[3], ("started", queued_id));
        }
        let promoted_finish =
            with_host(|host| host.device_fabric.next_deadline().unwrap().get());
        crate::advance_virtual_time(promoted_finish);
        assert_eq!(
            with_executor(|exec| exec.recv_mesg(99, ai_queue, false)),
            fn64_runtime::RecvMesgOutcome::Delivered(0xA1)
        );
    }

    #[test]
    fn raw_and_libultra_masked_zero_submissions_share_one_future_state() {
        for size in [0u32, 4] {
            crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
            crate::load_rom_with_fixed_pi_latency(Vec::new(), 1);
            assert!(crate::pi::write_raw_mmio_word(
                AI_CONTROL_REG,
                AI_CONTROL_DMA_ON
            ));
            assert!(crate::pi::write_raw_mmio_word(0xA450_0000, 0x2_000));
            assert!(crate::pi::write_raw_mmio_word(0xA450_0004, size));
            let raw = crate::device_evidence_snapshot();

            crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
            crate::load_rom_with_fixed_pi_latency(Vec::new(), 1);
            let mut submit = ctx_with(0xFFFF_FFFF_8000_2000, u64::from(size), 0);
            unsafe { osAiSetNextBuffer_recomp(std::ptr::null_mut(), &mut submit) };
            let managed = crate::device_evidence_snapshot();

            assert_eq!(submit.r2, 0);
            assert_eq!(managed, raw, "masked-zero size={size}");
        }
    }

    fn seed_guest_pcm_samples(rdram: &mut [u8], base_offset: usize, samples: &[i16]) {
        for (index, sample) in samples.iter().enumerate() {
            let physical = (base_offset + index * 2) ^ 2;
            rdram[physical..physical + 2].copy_from_slice(&sample.to_ne_bytes());
        }
    }

    fn install_capture_audio_backend(
        rdram: &mut [u8],
    ) -> std::sync::Arc<std::sync::Mutex<Vec<Vec<i16>>>> {
        use std::sync::{Arc, Mutex};

        struct CaptureBackend(Arc<Mutex<Vec<Vec<i16>>>>);
        impl fn64_audio::AudioBackend for CaptureBackend {
            fn create(
                &mut self,
                _cfg: &fn64_audio::AudioConfig,
            ) -> Result<(), fn64_audio::AudioError> {
                Ok(())
            }
            fn queue_samples(
                &mut self,
                pcm: fn64_audio::GuestPcm16<'_>,
            ) -> Result<(), fn64_audio::AudioError> {
                self.0.lock().unwrap().push(pcm.samples().to_vec());
                Ok(())
            }
            fn frames_remaining(
                &self,
            ) -> Result<fn64_audio::HostFrameCount, fn64_audio::AudioError> {
                Ok(fn64_audio::HostFrameCount::new(0))
            }
            fn set_frequency(&mut self, _sample_rate_hz: fn64_audio::GuestSampleRateHz) {}
        }

        let captured = Arc::new(Mutex::new(Vec::new()));
        crate::set_audio_backend(Box::new(CaptureBackend(captured.clone())), rdram.len());
        unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
        captured
    }

    #[test]
    fn raw_ai_8kib_boundary_delivers_live_pcm_from_carried_page() {
        configure_ntsc();
        crate::load_rom_with_fixed_pi_latency(Vec::new(), 1);
        let mut rdram = crate::test_support::process_lifetime_rdram_with_len(0x10_000);
        let expected_first: [i16; 4] = [973, 973, -342, -341];
        // Keep 0x2000..0x4000 zeroed and place live PCM at 0x4000..0x6000.
        // Guest libultra writes 0x4000/0x2000 first (setting the 8 KiB carry),
        // then writes 0x2000/0x2000 (pre-subtracting 0x2000 for hdwrBugFlag).
        seed_guest_pcm_samples(&mut rdram, 0x4000, &expected_first);
        let captured = install_capture_audio_backend(&mut rdram);

        assert!(crate::pi::write_raw_mmio_word(0xA450_0010, 0x08a4));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0014, 0x0f));
        assert!(crate::pi::write_raw_mmio_word(
            AI_CONTROL_REG,
            AI_CONTROL_DMA_ON
        ));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0000, 0x4000));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0004, 0x2000));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0000, 0x2000));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0004, 0x2000));

        let buffers = captured.lock().unwrap();
        assert_eq!(buffers.len(), 2);
        assert_eq!(&buffers[0][..4], &expected_first);
        assert_eq!(
            &buffers[1][..4],
            &expected_first,
            "second raw AI DMA must read 0x4000 (0x2000 + delayed 0x2000 carry), not zeroed 0x2000"
        );
    }

    #[test]
    fn os_ai_set_next_buffer_recomp_round_trips_8kib_boundary_via_hdwr_bug_workaround() {
        configure_ntsc();
        crate::load_rom_with_fixed_pi_latency(Vec::new(), 1);
        let mut rdram = crate::test_support::process_lifetime_rdram_with_len(0x10_000);
        let expected_first: [i16; 4] = [1551, -1951, 545, 1744];
        seed_guest_pcm_samples(&mut rdram, 0x4000, &expected_first);
        let captured = install_capture_audio_backend(&mut rdram);

        let mut freq = ctx_with(22_000, 0, 0);
        unsafe { osAiSetFrequency_recomp(rdram.as_mut_ptr(), &mut freq) };
        let mut first = ctx_with(0xFFFF_FFFF_8000_4000, 0x2000, 0);
        unsafe { osAiSetNextBuffer_recomp(rdram.as_mut_ptr(), &mut first) };
        assert_eq!(first.r2, 0);
        let mut second = ctx_with(0xFFFF_FFFF_8000_4000, 0x2000, 0);
        unsafe { osAiSetNextBuffer_recomp(rdram.as_mut_ptr(), &mut second) };
        assert_eq!(second.r2, 0);

        let buffers = captured.lock().unwrap();
        assert_eq!(buffers.len(), 2);
        assert_eq!(&buffers[0][..4], &expected_first);
        assert_eq!(
            &buffers[1][..4],
            &expected_first,
            "HostKernel osAiSetNextBuffer_recomp must pre-subtract 0x2000 so hardware carry restores 0x4000"
        );
    }

    #[test]
    fn mixed_raw_mmio_and_managed_ai_keep_hardware_carry_and_hdwr_bug_flag_separate() {
        configure_ntsc();
        crate::load_rom_with_fixed_pi_latency(Vec::new(), 1);
        let mut rdram = crate::test_support::process_lifetime_rdram_with_len(0x10_000);
        let at_2000: [i16; 4] = [111, -111, 222, -222];
        let at_4000: [i16; 4] = [333, -333, 444, -444];
        let at_6000: [i16; 4] = [555, -555, 666, -666];
        seed_guest_pcm_samples(&mut rdram, 0x2000, &at_2000);
        seed_guest_pcm_samples(&mut rdram, 0x4000, &at_4000);
        seed_guest_pcm_samples(&mut rdram, 0x6000, &at_6000);
        let captured = install_capture_audio_backend(&mut rdram);

        let mut freq = ctx_with(22_000, 0, 0);
        unsafe { osAiSetFrequency_recomp(rdram.as_mut_ptr(), &mut freq) };
        assert!(crate::pi::write_raw_mmio_word(
            AI_CONTROL_REG,
            AI_CONTROL_DMA_ON
        ));

        // 1) Raw MMIO boundary-ending DMA sets ONLY hardware ai_dma_address_carry,
        //    NOT HostKernel's software ai_next_buffer_bug_flag.
        assert!(crate::pi::write_raw_mmio_word(0xA450_0000, 0x4000));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0004, 0x2000));
        assert!(with_host(|host| host.device_fabric.ai_dma_address_carry()));
        assert!(!crate::host_evidence_snapshot().ai_next_buffer_bug_flag);

        // Subsequent managed call must NOT pre-subtract because its own software
        // hdwrBugFlag is false; hardware carry therefore shifts 0x4000 -> 0x6000.
        let mut managed = ctx_with(0xFFFF_FFFF_8000_4000, 0x2000, 0);
        unsafe { osAiSetNextBuffer_recomp(rdram.as_mut_ptr(), &mut managed) };
        assert_eq!(managed.r2, 0);
        assert_eq!(
            with_host(|host| host.device_fabric.snapshot().ai_dram_addr.offset()),
            0x4000,
            "managed call must not pre-subtract when only raw MMIO set hardware carry"
        );
        assert!(crate::host_evidence_snapshot().ai_next_buffer_bug_flag);
        assert!(with_host(|host| host.device_fabric.ai_dma_address_carry()));

        // Drain slot 0 so FIFO has room, then issue a raw non-boundary DMA that
        // consumes and clears hardware carry while leaving software hdwrBugFlag set.
        let d1 = with_host(|host| host.device_fabric.next_deadline().unwrap().get());
        crate::advance_virtual_time(d1);
        assert!(crate::pi::write_raw_mmio_word(0xA450_0000, 0x2000));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0004, 0x100));
        assert!(!with_host(|host| host.device_fabric.ai_dma_address_carry()));
        assert!(crate::host_evidence_snapshot().ai_next_buffer_bug_flag);

        // Drain slot 0 again, then managed call sees software hdwrBugFlag == true
        // and pre-subtracts 0x2000 -> 0x2000; hardware carry is false so PCM reads 0x2000.
        let d2 = with_host(|host| host.device_fabric.next_deadline().unwrap().get());
        crate::advance_virtual_time(d2);
        let mut managed2 = ctx_with(0xFFFF_FFFF_8000_4000, 0x100, 0);
        unsafe { osAiSetNextBuffer_recomp(rdram.as_mut_ptr(), &mut managed2) };
        assert_eq!(managed2.r2, 0);
        assert_eq!(
            with_host(|host| host.device_fabric.snapshot().ai_dram_addr.offset()),
            0x2000
        );
        assert!(!crate::host_evidence_snapshot().ai_next_buffer_bug_flag);
        assert!(!with_host(|host| host.device_fabric.ai_dma_address_carry()));

        let buffers = captured.lock().unwrap();
        assert_eq!(buffers.len(), 4);
        assert_eq!(&buffers[0][..4], &at_4000);
        assert_eq!(&buffers[1][..4], &at_6000);
        assert_eq!(&buffers[2][..4], &at_4000);
        assert_eq!(&buffers[3][..4], &at_2000);
    }

    #[test]
    fn os_ai_set_next_buffer_recomp_masked_zero_preserves_hdwr_bug_flag() {
        configure_ntsc();
        crate::load_rom_with_fixed_pi_latency(Vec::new(), 1);
        let mut rdram = crate::test_support::process_lifetime_rdram_with_len(0x10_000);
        let at_4000: [i16; 4] = [701, -701, 802, -802];
        seed_guest_pcm_samples(&mut rdram, 0x4000, &at_4000);
        let captured = install_capture_audio_backend(&mut rdram);

        let mut freq = ctx_with(22_000, 0, 0);
        unsafe { osAiSetFrequency_recomp(rdram.as_mut_ptr(), &mut freq) };

        // Case A: bug_flag starts false; a zero-length call at an 8 KiB-aligned
        // address (0x2000 + 0) must NOT spuriously arm ai_next_buffer_bug_flag.
        let mut zero_aligned = ctx_with(0xFFFF_FFFF_8000_2000, 0, 0);
        unsafe { osAiSetNextBuffer_recomp(rdram.as_mut_ptr(), &mut zero_aligned) };
        assert_eq!(zero_aligned.r2, 0);
        assert!(!crate::host_evidence_snapshot().ai_next_buffer_bug_flag);
        assert!(!with_host(|host| host.device_fabric.ai_dma_address_carry()));
        let d_zero1 = with_host(|host| host.device_fabric.next_deadline().unwrap().get());
        crate::advance_virtual_time(d_zero1);

        // Nonzero boundary-ending call at 0x4000..0x6000 plays from 0x4000 and arms both flags.
        let mut boundary = ctx_with(0xFFFF_FFFF_8000_4000, 0x2000, 0);
        unsafe { osAiSetNextBuffer_recomp(rdram.as_mut_ptr(), &mut boundary) };
        assert_eq!(boundary.r2, 0);
        assert_eq!(
            with_host(|host| host.device_fabric.snapshot().ai_dram_addr.offset()),
            0x4000
        );
        assert!(crate::host_evidence_snapshot().ai_next_buffer_bug_flag);
        assert!(with_host(|host| host.device_fabric.ai_dma_address_carry()));

        // Case B: while bug_flag is true, masked-zero calls (0 and sub-8-byte 4)
        // neither pre-subtract nor clear ai_next_buffer_bug_flag.
        let mut zero_midpage = ctx_with(0xFFFF_FFFF_8000_0400, 4, 0);
        unsafe { osAiSetNextBuffer_recomp(rdram.as_mut_ptr(), &mut zero_midpage) };
        assert_eq!(zero_midpage.r2, 0);
        assert_eq!(
            with_host(|host| host.device_fabric.snapshot().ai_dram_addr.offset()),
            0x0400
        );
        assert!(crate::host_evidence_snapshot().ai_next_buffer_bug_flag);
        assert!(with_host(|host| host.device_fabric.ai_dma_address_carry()));

        // Drain both slots; next nonzero call must still cancel carry cleanly.
        let d_boundary = with_host(|host| host.device_fabric.next_deadline().unwrap().get());
        crate::advance_virtual_time(d_boundary);
        let d_zero2 = with_host(|host| host.device_fabric.next_deadline().unwrap().get());
        crate::advance_virtual_time(d_zero2);

        let mut after_zero = ctx_with(0xFFFF_FFFF_8000_4000, 0x1000, 0);
        unsafe { osAiSetNextBuffer_recomp(rdram.as_mut_ptr(), &mut after_zero) };
        assert_eq!(after_zero.r2, 0);
        assert_eq!(
            with_host(|host| host.device_fabric.snapshot().ai_dram_addr.offset()),
            0x2000
        );
        assert!(!crate::host_evidence_snapshot().ai_next_buffer_bug_flag);
        assert!(!with_host(|host| host.device_fabric.ai_dma_address_carry()));

        let buffers = captured.lock().unwrap();
        assert_eq!(buffers.len(), 2);
        assert_eq!(&buffers[0][..4], &at_4000);
        assert_eq!(&buffers[1][..4], &at_4000);
    }

    #[test]
    fn os_ai_set_next_buffer_recomp_fifo_full_retry_does_not_corrupt_flags() {
        configure_ntsc();
        crate::load_rom_with_fixed_pi_latency(Vec::new(), 1);
        let mut rdram = crate::test_support::process_lifetime_rdram_with_len(0x10_000);
        let at_6000: [i16; 4] = [919, -919, 1020, -1020];
        seed_guest_pcm_samples(&mut rdram, 0x6000, &at_6000);
        let captured = install_capture_audio_backend(&mut rdram);

        let mut freq = ctx_with(22_000, 0, 0);
        unsafe { osAiSetFrequency_recomp(rdram.as_mut_ptr(), &mut freq) };

        // Fill slot 0 (non-boundary) and slot 1 (ends on 0x6000 -> both flags true).
        let mut s0 = ctx_with(0xFFFF_FFFF_8000_1000, 0x100, 0);
        unsafe { osAiSetNextBuffer_recomp(rdram.as_mut_ptr(), &mut s0) };
        assert_eq!(s0.r2, 0);
        let mut s1 = ctx_with(0xFFFF_FFFF_8000_4000, 0x2000, 0);
        unsafe { osAiSetNextBuffer_recomp(rdram.as_mut_ptr(), &mut s1) };
        assert_eq!(s1.r2, 0);
        assert!(crate::host_evidence_snapshot().ai_next_buffer_bug_flag);
        assert!(with_host(|host| host.device_fabric.ai_dma_address_carry()));

        // Full FIFO retry with a non-boundary buffer returns -1 without clearing flags.
        let mut full_retry = ctx_with(0xFFFF_FFFF_8000_6000, 0x100, 0);
        unsafe { osAiSetNextBuffer_recomp(rdram.as_mut_ptr(), &mut full_retry) };
        assert_eq!(full_retry.r2, u64::MAX);
        assert_eq!(
            with_host(|host| host.device_fabric.snapshot().ai_dram_addr.offset()),
            0x4000
        );
        assert!(crate::host_evidence_snapshot().ai_next_buffer_bug_flag);
        assert!(with_host(|host| host.device_fabric.ai_dma_address_carry()));

        // Drain slot 0 and retry: pre-subtraction + carry restores 0x6000 and clears both flags.
        let d0 = with_host(|host| host.device_fabric.next_deadline().unwrap().get());
        crate::advance_virtual_time(d0);
        let mut accepted_retry = ctx_with(0xFFFF_FFFF_8000_6000, 0x100, 0);
        unsafe { osAiSetNextBuffer_recomp(rdram.as_mut_ptr(), &mut accepted_retry) };
        assert_eq!(accepted_retry.r2, 0);
        assert_eq!(
            with_host(|host| host.device_fabric.snapshot().ai_dram_addr.offset()),
            0x4000
        );
        assert!(!crate::host_evidence_snapshot().ai_next_buffer_bug_flag);
        assert!(!with_host(|host| host.device_fabric.ai_dma_address_carry()));

        // Now both flags are false and FIFO is full again; a boundary-ending full retry
        // must return -1 without setting either flag.
        let mut full_boundary = ctx_with(0xFFFF_FFFF_8000_4000, 0x2000, 0);
        unsafe { osAiSetNextBuffer_recomp(rdram.as_mut_ptr(), &mut full_boundary) };
        assert_eq!(full_boundary.r2, u64::MAX);
        assert!(!crate::host_evidence_snapshot().ai_next_buffer_bug_flag);
        assert!(!with_host(|host| host.device_fabric.ai_dma_address_carry()));

        let buffers = captured.lock().unwrap();
        assert_eq!(buffers.len(), 3);
        assert_eq!(&buffers[2][..4], &at_6000);
    }

    #[test]
    fn os_ai_set_next_buffer_recomp_kseg0_base_wraps_physical_subtraction_and_restores_zero() {
        configure_ntsc();
        crate::load_rom_with_fixed_pi_latency(Vec::new(), 1);
        let mut rdram = crate::test_support::process_lifetime_rdram_with_len(0x10_000);
        let at_zero: [i16; 4] = [1234, -1234, 2345, -2345];
        seed_guest_pcm_samples(&mut rdram, 0x0000, &at_zero);
        let captured = install_capture_audio_backend(&mut rdram);

        let mut freq = ctx_with(22_000, 0, 0);
        unsafe { osAiSetFrequency_recomp(rdram.as_mut_ptr(), &mut freq) };

        // Transfer 1 ends at 0x6000 -> arms both hardware carry and software bug flag.
        let mut first = ctx_with(0xFFFF_FFFF_8000_4000, 0x2000, 0);
        unsafe { osAiSetNextBuffer_recomp(rdram.as_mut_ptr(), &mut first) };
        assert_eq!(first.r2, 0);
        assert!(crate::host_evidence_snapshot().ai_next_buffer_bug_flag);

        // Transfer 2 targets KSEG0 base 0x8000_0000 (physical 0x0000_0000):
        // software pre-subtraction writes 0x00ff_e000, hardware +0x2000 mod 2^24 restores 0x0000_0000.
        let mut base_buf = ctx_with(0xFFFF_FFFF_8000_0000, 0x1000, 0);
        unsafe { osAiSetNextBuffer_recomp(rdram.as_mut_ptr(), &mut base_buf) };
        assert_eq!(base_buf.r2, 0);
        assert_eq!(
            with_host(|host| host.device_fabric.snapshot().ai_dram_addr.offset()),
            0x00ff_e000,
            "KSEG0 base pre-subtraction must wrap within the 24-bit AI address domain"
        );
        assert!(!crate::host_evidence_snapshot().ai_next_buffer_bug_flag);
        assert!(!with_host(|host| host.device_fabric.ai_dma_address_carry()));

        let buffers = captured.lock().unwrap();
        assert_eq!(buffers.len(), 2);
        assert_eq!(&buffers[1][..4], &at_zero);
    }

    #[test]
    fn raw_mmio_full_fifo_nonzero_write_ignores_without_panicking() {
        configure_ntsc();
        crate::load_rom_with_fixed_pi_latency(Vec::new(), 1);
        let mut rdram = crate::test_support::process_lifetime_rdram_with_len(0x10_000);
        let at_6000: [i16; 4] = [414, -414, 515, -515];
        seed_guest_pcm_samples(&mut rdram, 0x6000, &at_6000);
        let captured = install_capture_audio_backend(&mut rdram);

        assert!(crate::pi::write_raw_mmio_word(0xA450_0010, 0x08a4));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0014, 0x0f));
        assert!(crate::pi::write_raw_mmio_word(
            AI_CONTROL_REG,
            AI_CONTROL_DMA_ON
        ));

        // Fill slot 0 (non-boundary) and slot 1 (ends on 0x2000 boundary -> carry=true).
        assert!(crate::pi::write_raw_mmio_word(0xA450_0000, 0x1000));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0004, 0x80));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0000, 0x1000));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0004, 0x1000));
        assert!(with_host(|host| host.device_fabric.ai_dma_address_carry()));
        assert_eq!(captured.lock().unwrap().len(), 2);

        // 3rd raw MMIO write while FULL must not panic, must preserve AI_DRAM_ADDR
        // and ai_dma_address_carry, and must not deliver extra PCM.
        assert!(crate::pi::write_raw_mmio_word(0xA450_0000, 0x4000));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0004, 0x80));
        assert_eq!(
            with_host(|host| host.device_fabric.snapshot().ai_dram_addr.offset()),
            0x1000
        );
        assert!(with_host(|host| host.device_fabric.ai_dma_address_carry()));
        assert_eq!(captured.lock().unwrap().len(), 2);

        // Drain slot 0 and enqueue via raw MMIO: preserved carry shifts 0x4000 -> 0x6000.
        let d0 = with_host(|host| host.device_fabric.next_deadline().unwrap().get());
        crate::advance_virtual_time(d0);
        assert!(crate::pi::write_raw_mmio_word(0xA450_0000, 0x4000));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0004, 0x80));
        assert!(!with_host(|host| host.device_fabric.ai_dma_address_carry()));

        let buffers = captured.lock().unwrap();
        assert_eq!(buffers.len(), 3);
        assert_eq!(&buffers[2][..4], &at_6000);
    }

    #[test]
    fn raw_mmio_full_fifo_zero_len_after_arm_vi_retrace_does_not_panic() {
        configure_ntsc();
        crate::load_rom_with_fixed_pi_latency(Vec::new(), 1);
        let mut rdram = crate::test_support::process_lifetime_rdram_with_len(0x10_000);
        let captured = install_capture_audio_backend(&mut rdram);

        assert!(crate::pi::write_raw_mmio_word(0xA450_0010, 0x08a4));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0014, 0x0f));
        assert!(crate::pi::write_raw_mmio_word(
            AI_CONTROL_REG,
            AI_CONTROL_DMA_ON
        ));

        // Fill slot 0 (non-boundary) and slot 1 (ends on 0x2000 boundary -> carry=true).
        assert!(crate::pi::write_raw_mmio_word(0xA450_0000, 0x1000));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0004, 0x80));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0000, 0x1000));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0004, 0x1000));
        assert!(with_host(|host| host.device_fabric.ai_dma_address_carry()));
        assert_eq!(captured.lock().unwrap().len(), 2);
        let full_before = with_host(|host| host.device_fabric.evidence_snapshot());

        // Clear the typed TV standard so `ai_sample_rate_hz()` would fail with
        // `AiClockUnconfigured`, then issue raw zero / masked-zero AI_LEN writes.
        crate::vi::arm_vi_retrace(10);
        assert_eq!(
            with_host(|host| host.device_fabric.ai_sample_rate_hz()),
            Err(fn64_runtime::DeviceFault::AiClockUnconfigured)
        );

        assert!(crate::pi::write_live_device_mmio(0xFFFF_FFFF_A450_0004, 0));
        assert!(crate::pi::write_live_device_mmio(
            0xFFFF_FFFF_A450_0004,
            0x7
        ));
        assert!(with_host(|host| host.device_fabric.ai_dma_address_carry()));
        assert_eq!(captured.lock().unwrap().len(), 2);

        // Restore TV standard to snapshot AI FIFO and carry state end-to-end.
        configure_ntsc();
        let full_after = with_host(|host| host.device_fabric.evidence_snapshot());
        assert_eq!(full_after.current_ai, full_before.current_ai);
        assert_eq!(full_after.queued_ai, full_before.queued_ai);
        assert_eq!(
            full_after.ai_dma_address_carry,
            full_before.ai_dma_address_carry
        );
        assert_eq!(full_after.next_ai_dma_id, full_before.next_ai_dma_id);
        assert_eq!(
            full_after.guest.ai_dram_addr,
            full_before.guest.ai_dram_addr
        );
        assert_eq!(full_after.guest.ai_status, full_before.guest.ai_status);
    }

    #[test]
    fn ai_idle_silence_preserves_fractional_remainder_across_repeated_gaps() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        struct SilenceCounter(Arc<AtomicUsize>);
        impl AudioBackend for SilenceCounter {
            fn create(
                &mut self,
                _cfg: &fn64_audio::AudioConfig,
            ) -> Result<(), fn64_audio::AudioError> {
                Ok(())
            }
            fn queue_samples(
                &mut self,
                _pcm: fn64_audio::GuestPcm16<'_>,
            ) -> Result<(), fn64_audio::AudioError> {
                Ok(())
            }
            fn queue_idle_silence(
                &mut self,
                guest_frames: usize,
            ) -> Result<(), fn64_audio::AudioError> {
                self.0.fetch_add(guest_frames, Ordering::Relaxed);
                Ok(())
            }
            fn frames_remaining(
                &self,
            ) -> Result<fn64_audio::HostFrameCount, fn64_audio::AudioError> {
                Ok(fn64_audio::HostFrameCount::ZERO)
            }
            fn set_frequency(&mut self, _sample_rate_hz: fn64_audio::GuestSampleRateHz) {}
        }

        let _ = crate::teardown_and_reset_session();
        let silence_frames = Arc::new(AtomicUsize::new(0));
        set_audio_backend(Box::new(SilenceCounter(Arc::clone(&silence_frames))), 4096);
        let period = fn64_runtime::device::AiSamplePeriod::new(48_681_812, 1_520);
        crate::task_dispatch::notify_audio_sample_period(period);

        // 1,000 separate idle gaps of 2,000 master cycles each (~0.683 frames per gap).
        // Discarding the fractional remainder at DMA boundaries drops all 683 frames!
        let mut cycle = 10_000u64;
        for i in 1..=1_000u64 {
            crate::task_dispatch::note_audio_dma_completed_idle(cycle);
            cycle += 2_000;
            crate::task_dispatch::flush_audio_idle_silence_to(cycle, true);
            // Simulate an ordinary DMA start between gaps (must keep remainder).
            crate::task_dispatch::notify_audio_dma_started(fn64_runtime::AiDmaStart {
                id: fn64_runtime::AiDmaId::new(i),
                request: fn64_runtime::AiDmaRequest {
                    dram_addr: fn64_runtime::RdramAddr::from_offset(0),
                    len: 128,
                    sample_rate_hz: period.floor_hz(),
                },
                started_at: fn64_runtime::EmulatedInstant::new(cycle),
                dacrate: 1_519,
            });
            cycle += 5_000;
        }
        let expected = ((1_000u128 * 2_000u128 * u128::from(period.video_clock_hz()))
            / (u128::from(fn64_runtime::CPU_CLOCK_HZ) * u128::from(period.dacrate_plus_one())))
            as usize;
        assert_eq!(expected, 683);
        assert_eq!(
            silence_frames.load(Ordering::Relaxed),
            expected,
            "fractional audio time remainder must survive ordinary DMA boundaries"
        );

        // Explicit timeline reset clears the carried remainder.
        crate::task_dispatch::reset_audio_idle_silence_tracking();
        crate::task_dispatch::note_audio_dma_completed_idle(cycle);
        crate::task_dispatch::flush_audio_idle_silence_to(cycle + 2_000, true);
        assert_eq!(
            silence_frames.load(Ordering::Relaxed),
            expected,
            "after timeline reset a single sub-frame 2,000-cycle gap emits 0 frames"
        );
    }

    #[test]
    fn ai_dma_queued_zero_length_transfer_arms_idle_silence_on_retirement() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        struct SilenceCounter(Arc<AtomicUsize>);
        impl AudioBackend for SilenceCounter {
            fn create(
                &mut self,
                _cfg: &fn64_audio::AudioConfig,
            ) -> Result<(), fn64_audio::AudioError> {
                Ok(())
            }
            fn queue_samples(
                &mut self,
                _pcm: fn64_audio::GuestPcm16<'_>,
            ) -> Result<(), fn64_audio::AudioError> {
                Ok(())
            }
            fn queue_idle_silence(
                &mut self,
                guest_frames: usize,
            ) -> Result<(), fn64_audio::AudioError> {
                self.0.fetch_add(guest_frames, Ordering::Relaxed);
                Ok(())
            }
            fn frames_remaining(
                &self,
            ) -> Result<fn64_audio::HostFrameCount, fn64_audio::AudioError> {
                Ok(fn64_audio::HostFrameCount::ZERO)
            }
            fn set_frequency(&mut self, _sample_rate_hz: fn64_audio::GuestSampleRateHz) {}
        }

        let _ = crate::teardown_and_reset_session();
        crate::load_rom_with_fixed_pi_latency(Vec::new(), 1);
        let rdram = crate::test_support::process_lifetime_rdram_with_len(
            fn64_runtime::rdram::DEFAULT_RDRAM_SIZE,
        );
        let _ = install_capture_audio_backend(rdram);
        crate::test_support::install_complete_render_backend(rdram.len());

        let silence_frames = Arc::new(AtomicUsize::new(0));
        set_audio_backend(
            Box::new(SilenceCounter(Arc::clone(&silence_frames))),
            rdram.len(),
        );

        // Configure NTSC video clock + live VI mode timing, set ~32 kHz DAC
        // rate (DACRATE=1519, BITRATE=15), and enable DMA via raw MMIO.
        configure_ntsc();
        crate::vi::program_vi_mode_timing(3093, 525);
        assert!(crate::pi::write_raw_mmio_word(0xA450_0010, 1_519));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0014, 15));
        assert!(crate::pi::write_raw_mmio_word(
            AI_CONTROL_REG,
            AI_CONTROL_DMA_ON
        ));

        // Slot 0: playing nonzero DMA (64 bytes = 16 stereo frames).
        assert!(crate::pi::write_raw_mmio_word(0xA450_0000, 0x1000));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0004, 64));

        // Slot 1: queued masked-zero-length transfer behind slot 0.
        assert!(crate::pi::write_raw_mmio_word(0xA450_0000, 0x1040));
        assert!(crate::pi::write_raw_mmio_word(0xA450_0004, 4)); // masks to 0 bytes

        let slot0_deadline = with_host(|host| {
            host.device_fabric
                .evidence_snapshot()
                .current_ai
                .expect("slot 0 active")
                .deadline
                .get()
        });
        // Advance to slot 0 completion: promotes masked-zero slot 1 so BUSY stays set.
        crate::advance_virtual_time(slot0_deadline);
        let status_after_slot0 = with_host(|host| host.device_fabric.ai_status());
        assert_ne!(
            status_after_slot0 & fn64_runtime::AI_STATUS_BUSY,
            0,
            "promoted masked-zero slot keeps AI_STATUS_BUSY asserted"
        );
        assert_eq!(silence_frames.load(Ordering::Relaxed), 0);

        // Advance to slot 1 retirement: emits NO AiDmaComplete, clears BUSY,
        // and MUST arm idle-silence tracking.
        let slot1_deadline = with_host(|host| {
            host.device_fabric
                .evidence_snapshot()
                .current_ai
                .expect("masked-zero slot 1 active")
                .deadline
                .get()
        });
        crate::advance_virtual_time(slot1_deadline);
        let status_after_slot1 = with_host(|host| host.device_fabric.ai_status());
        assert_eq!(
            status_after_slot1 & fn64_runtime::AI_STATUS_BUSY,
            0,
            "AI_STATUS_BUSY clears on zero-length slot retirement"
        );

        // Advance across the next VI retrace: idle silence must now be emitted.
        let next_vi = crate::next_vi_instant().expect("VI retrace scheduled").get();
        crate::advance_virtual_time(next_vi);
        assert!(
            silence_frames.load(Ordering::Relaxed) > 0,
            "retiring a queued zero-length AI transfer must start idle silence pacing"
        );
    }
}
