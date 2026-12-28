use super::*;

// ---------------------------------------------------------------------
// VI family: real, host-state-backed implementations (this wave). See
// fn64_runtime::vi's module doc for the design (host hardware STATE model,
// not a VI-manager thread -- that role is the executor's OS_EVENT_VI
// delivery, already wired via osSetEventMesg_recomp + Executor::advance_time
// per rung 11's osCreateViManager evidence). Every real call site's exact
// argument register per profile.toml's byte-cited rung-11 writeup
// (func_80001410's VI bring-up sequence): `osViSetMode(a0=mode_ptr)`,
// `osViSetSpecialFeatures(a0=feature commands)`, X/Y scale (`f12=scale`),
// `osViSwapBuffer(a0=frameBufPtr)`, `osViBlack(a0=active)`.
// ---------------------------------------------------------------------

/// `osCreateViManager(OSPri pri)` -- `a0`=`ctx->r4` (unused; see doc below).
/// A direct `FuncEntry.func` slot in `recomp_overlays.inl` (N64Recomp skips
/// codegen for it entirely, per `games/NWXE/profile.toml`'s rung-11
/// identification of `func_80032B90`). Real libultra semantics spin up a
/// dedicated VI-manager thread that owns retrace/counter event delivery;
/// per `docs/DESIGN.md` section 2's single-executor-coroutine model, that
/// role is already the shared `DeviceFabric` VI schedule plus the executor's
/// `deliver_vi_retrace` queue machinery --
/// there is no second host thread to spin up here. This shim's real, tested
/// effect is therefore intentionally a safe no-op beyond existing as a
/// callable symbol: no separate VI-manager state needs establishing that
/// `Executor::new`'s `Default` didn't already establish, matching the same
/// reasoning `osInitialize_recomp`'s doc comment gives for its own no-op
/// status.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osCreateViManager_recomp(_rdram: *mut u8, _ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osCreateViManager_recomp", || {})
}

/// `osViSetEvent(OSMesgQueue *mq, OSMesg msg, u32 retraceCount)` -- `a0`=mq
/// (`ctx->r4`), `a1`=msg (`ctx->r5`), `a2`=retraceCount
/// (`ctx->r6`). A direct `FuncEntry.func` slot (rung 11: `func_80032ED0`, exact
/// 0x58 size match vs donor, `->0x10=mq(a0), ->0x14=msg(a1)`) -- writes
/// directly into the VI manager's own internal retrace-notification target,
/// a mechanism `games/NWXE/profile.toml`'s rung-11 writeup documents as
/// DISTINCT from `osSetEventMesg`'s general `OS_EVENT_*` table (both may be
/// registered and both fire on the same retrace tick, per
/// `Executor::advance_time`'s doc comment).
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osViSetEvent_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osViSetEvent_recomp", || {
        let ctx = unsafe { &*ctx };
        let mq_addr = RdramAddr::from_gpr(ctx.r4);
        let msg: Mesg = ctx.r5 as u32;
        let retrace_count = ctx.r6 as u32;
        with_executor(|exec| exec.vi_set_event(mq_addr, msg, retrace_count));
    })
}

/// `osViSetMode(OSViMode *mode)` -- `a0` = `ctx->r4`, the mode-table vram
/// pointer (rung 11: `func_80032F30`, exact 0x4C size match vs donor,
/// `->0x8=mode(s0)`). The public libultra `os_vi.h` definitions give the
/// clean-room `OSViMode`/`OSViCommonRegs`/`OSViFieldRegs` layout. Decode its
/// common and both field register images now, then let the shared VI device
/// latch the common image and parity-selected field at V-blank.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osViSetMode_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osViSetMode_recomp", || {
        let ctx = unsafe { &*ctx };
        let mode_ptr = ctx.r4 as u32;
        assert!(!rdram.is_null(), "osViSetMode: null RDRAM pointer");
        let mode = RdramAddr::from_gpr(ctx.r4);
        let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram) };
        let read = |offset| unsafe {
            storage.read_u32(
                mode.checked_add(offset)
                    .expect("osViSetMode OSViMode field address overflow"),
            )
        };
        let registers = [
            read(4),  // VI_STATUS <- common.ctrl
            0,        // VI_ORIGIN <- framebuffer base + selected field.origin
            read(8),  // VI_WIDTH <- common.width
            0,        // VI_INTR <- selected field.vIntr
            0,        // VI_CURRENT is sampled/ack-only, never mode state
            read(12), // VI_BURST <- common.burst
            read(16), // VI_V_SYNC <- common.vSync
            read(20), // VI_H_SYNC <- common.hSync
            read(24), // VI_LEAP <- common.leap
            read(28), // VI_H_START <- common.hStart
            0,        // VI_V_START <- selected field.vStart
            0,        // VI_V_BURST <- selected field.vBurst
            read(32), // VI_X_SCALE <- common.xScale
            0,        // VI_Y_SCALE <- selected field.yScale
        ];
        let fields = [
            [read(40), read(44), read(48), read(52), read(56)],
            [read(60), read(64), read(68), read(72), read(76)],
        ];
        crate::pi::queue_live_vi_mode(registers, fields);
        with_executor(|exec| exec.vi_set_mode(mode_ptr));
    })
}

/// `osViSetSpecialFeatures(u32 func)` -- `a0` = `ctx->r4` (rung 11:
/// `func_80032F80`, exact 0x164 size match vs donor). The public VI manual
/// defines ON/OFF command pairs for gamma, gamma dither, divot, and the
/// dither filter; calls accumulate against the queued mode/control image and
/// latch at the next retrace.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osViSetSpecialFeatures_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osViSetSpecialFeatures_recomp", || {
        let ctx = unsafe { &*ctx };
        let features = ctx.r4 as u32;
        crate::pi::queue_live_vi_special_features(features);
        with_executor(|exec| exec.vi_set_special_features(features));
    })
}

/// `osViSetYScale(f32 scale)` -- the o32 float-argument convention passes
/// `scale` in `$f12`, not a GPR; `recomp_context`'s `f12: Fpr` union's
/// `halves.0` is the float half the compiler emits for a single-precision
/// arg per `recomp.h`'s calling-convention codegen (rung 11: `func_800330F0`,
/// exact 0x44 size match vs donor, `swc1 $fs0 -> 0x24`).
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osViSetYScale_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osViSetYScale_recomp", || {
        let ctx = unsafe { &*ctx };
        let scale = unsafe { ctx.f12.halves.0 };
        crate::pi::queue_live_vi_y_scale(scale);
        with_executor(|exec| exec.vi_set_y_scale(scale));
    })
}

/// `osViSetXScale(f32 scale)` -- horizontal counterpart to
/// `osViSetYScale_recomp`, with the same public libultra single-precision
/// signature and therefore the same o32 `$f12` argument representation.
/// The VI state retains both axes independently so later register-level VI
/// output can consume the requested horizontal scale without an ABI change.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osViSetXScale_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osViSetXScale_recomp", || {
        let ctx = unsafe { &*ctx };
        let scale = unsafe { ctx.f12.halves.0 };
        crate::pi::queue_live_vi_x_scale(scale);
        with_executor(|exec| exec.vi_set_x_scale(scale));
    })
}

/// `osViSwapBuffer(void *frameBufPtr)` -- `a0` = `ctx->r4` (rung 11:
/// `func_80033140`, exact 0x44 size match vs donor, `->0x4=framebuffer(s0)`).
/// This is the task's framebuffer-capture trigger point: the returned
/// `RdramAddr` is exactly what a host driver (`fn64-shell`/the boot harness)
/// needs to hash/dump the pointed-to fb region on every swap -- see
/// `Executor::vi_swap_buffer`'s doc comment for why the value is handed
/// back rather than only stored.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osViSwapBuffer_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osViSwapBuffer_recomp", || {
        let ctx = unsafe { &*ctx };
        let frame_buf = RdramAddr::from_gpr(ctx.r4);
        with_executor(|exec| {
            exec.vi_swap_buffer(frame_buf);
        });
    })
}

/// `osViBlack(u8 active)` -- `a0` = `ctx->r4` (rung 11: `func_800334A0`,
/// exact 0x5C size match vs donor, toggles state bit 0x20 set/clear on
/// `arg&0xFF`).
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osViBlack_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osViBlack_recomp", || {
        let ctx = unsafe { &*ctx };
        let active = (ctx.r4 & 0xFF) != 0;
        with_executor(|exec| exec.vi_set_black(active));
    })
}

/// `osViFade(u8 active, u16 factor)` -- public VI-manager scanout effect.
/// The 10-bit factor interpolates corresponding pixels from the first two
/// framebuffer rows; the latched result fills the screen at V-blank.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osViFade_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osViFade_recomp", || {
        let ctx = unsafe { &*ctx };
        let active = (ctx.r4 & 0xff) != 0;
        let factor = (ctx.r5 & 0xffff) as u16;
        with_executor(|exec| exec.vi_set_fade(active, factor));
    })
}

/// `osViRepeatLine(u8 active)` -- repeat the first framebuffer row over the
/// entire scanout image beginning at the next V-blank.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osViRepeatLine_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osViRepeatLine_recomp", || {
        let ctx = unsafe { &*ctx };
        with_executor(|exec| exec.vi_set_repeat_line((ctx.r4 & 0xff) != 0));
    })
}

/// Read the currently displayed VI framebuffer's RDRAM address, if any --
/// the boot harness's polling hook for the task's "on every osViSwapBuffer,
/// hash the pointed-to fb region" requirement, since a harness driving the
/// executor from outside this crate has no other way to observe
/// `ViState::current_framebuffer` (it's private to `fn64-runtime`'s
/// `Executor`, per this crate's existing "no raw field access" convention).
pub fn current_vi_framebuffer() -> Option<u32> {
    with_executor(|exec| exec.vi().current_framebuffer.map(|a| a.offset()))
}

/// Read the framebuffer most recently queued for the next V-blank.
pub fn next_vi_framebuffer() -> Option<u32> {
    with_executor(|exec| exec.vi().next_framebuffer.map(|a| a.offset()))
}

/// The physical address the video interface is actually scanning out, read
/// from the VI_ORIGIN register rather than from `osViSwapBuffer` bookkeeping.
///
/// Prefer this over [`current_vi_framebuffer`] in a presenter. The two agree
/// for a game that swaps through libultra, but only this one is defined for a
/// game that programs VI_ORIGIN directly -- see
/// `DeviceFabric::vi_origin`'s doc comment for the WM2000 case that makes the
/// distinction load-bearing. [`current_vi_framebuffer`] remains the right
/// answer when the question is specifically "what did the guest last pass to
/// `osViSwapBuffer`" (framebuffer hashing keyed to that call, for instance).
pub fn scanout_vi_framebuffer() -> Option<u32> {
    with_host(|host| host.device_fabric.vi_origin())
}

/// Read the live VI status/control register used by host-side presenters.
///
/// Cheap: a direct read of `vi_registers[0]` off the device fabric, the same
/// value `read_live_device_mmio(0xA440_0000)` returns but WITHOUT the MMIO
/// address-decode that read routes through. `vi_blanked` is called once per
/// presented frame, so the decode cost (~4.6 ms observed) is not acceptable
/// there -- see the regression that made this a direct accessor.
pub fn vi_status() -> u32 {
    with_host(|host| host.device_fabric.vi_control())
}

/// Whether the live VI must present black instead of reading framebuffer bytes.
///
/// This mirrors the renderer scanout admission rule: either the latched
/// `osViBlack` state or VI pixel type zero blanks the output.
pub fn vi_blanked() -> bool {
    with_executor(|exec| exec.vi().blanked) || vi_status() & 3 == 0
}

/// The total number of `osViSwapBuffer` calls observed so far -- see
/// `current_vi_framebuffer`'s doc comment for why this crate exposes a
/// plain function rather than requiring the harness to reach into
/// `Executor` directly.
pub fn vi_swap_count() -> u64 {
    with_executor(|exec| exec.vi().swap_count)
}

/// The renderer-owned pixel stage that one successful host presentation
/// consumed. This label stays attached when stage-specific generation types
/// are projected into a shared diagnostic stream.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PresentedViFieldStage {
    Source,
    PostVi,
}

impl PresentedViFieldStage {
    pub const fn serialized_name(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::PostVi => "post_vi",
        }
    }
}

/// Process-monotonic identity minted by the ABI after one successful backend
/// presentation. A shell retains the last consumed value so an expose event
/// cannot reuse an older field as though it belonged to a new retrace.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PresentedSourceFieldGeneration(pub(crate) std::num::NonZeroU64);

impl PresentedSourceFieldGeneration {
    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

/// One move-only backend source-field result bound to the ABI presentation
/// generation that requested it.
pub enum PresentedSourceFieldDelivery {
    Ready {
        generation: PresentedSourceFieldGeneration,
        retrace_at: fn64_runtime::EmulatedInstant,
        field: fn64_render::PresentedSourceField,
    },
    Unsupported {
        generation: PresentedSourceFieldGeneration,
        retrace_at: fn64_runtime::EmulatedInstant,
        presentation: fn64_render::ViPresentation,
    },
}

impl PresentedSourceFieldDelivery {
    pub const fn stage(&self) -> PresentedViFieldStage {
        PresentedViFieldStage::Source
    }

    pub const fn generation(&self) -> PresentedSourceFieldGeneration {
        match self {
            Self::Ready { generation, .. } | Self::Unsupported { generation, .. } => *generation,
        }
    }

    /// Exact VI edge carried by the presentation that produced this delivery.
    pub const fn retrace_at(&self) -> fn64_runtime::EmulatedInstant {
        match self {
            Self::Ready { retrace_at, .. } | Self::Unsupported { retrace_at, .. } => *retrace_at,
        }
    }
}

/// Consume the latest unclaimed backend presentation result. `None` means no
/// retrace has completed since the prior take; redraw/expose code must reuse
/// its already-owned RGBA bytes rather than fabricate a stale generation.
pub fn take_presented_source_field() -> Option<PresentedSourceFieldDelivery> {
    crate::task_dispatch::PENDING_PRESENTED_SOURCE_FIELD.with(|pending| pending.borrow_mut().take())
}

/// Post-VI retrace ordinal within a session, including skipped joins.
/// Source and post-VI deliveries use distinct identities so a
/// host cannot relabel one stage as the other while retaining old pixels.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PresentedPostViFieldGeneration(pub(crate) std::num::NonZeroU64);

impl PresentedPostViFieldGeneration {
    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

/// One move-only backend post-VI result bound to the ABI presentation
/// generation and exact emulated retrace that requested it.
pub enum PresentedPostViFieldDelivery {
    Ready {
        generation: PresentedPostViFieldGeneration,
        retrace_at: fn64_runtime::EmulatedInstant,
        field: fn64_render::PresentedPostViField,
    },
    Unsupported {
        generation: PresentedPostViFieldGeneration,
        retrace_at: fn64_runtime::EmulatedInstant,
        presentation: fn64_render::ViPresentation,
    },
}

impl PresentedPostViFieldDelivery {
    pub const fn stage(&self) -> PresentedViFieldStage {
        PresentedViFieldStage::PostVi
    }

    pub const fn generation(&self) -> PresentedPostViFieldGeneration {
        match self {
            Self::Ready { generation, .. } | Self::Unsupported { generation, .. } => *generation,
        }
    }

    pub const fn retrace_at(&self) -> fn64_runtime::EmulatedInstant {
        match self {
            Self::Ready { retrace_at, .. } | Self::Unsupported { retrace_at, .. } => *retrace_at,
        }
    }
}

/// Consume the latest unclaimed post-VI result. This slot is deliberately
/// separate from [`take_presented_source_field`]; neither stage can satisfy
/// the other's typed take.
pub fn take_presented_post_vi_field() -> Option<PresentedPostViFieldDelivery> {
    crate::task_dispatch::PENDING_PRESENTED_POST_VI_FIELD
        .with(|pending| pending.borrow_mut().take())
}

/// Inspect the latest backend field before deciding whether to request a
/// redraw. A later OS expose still owns the right to take this delivery.
/// The callback must not consume or replace either pending delivery.
pub fn inspect_pending_vi_fields<R>(
    inspect: impl FnOnce(
        Option<&PresentedPostViFieldDelivery>,
        Option<&PresentedSourceFieldDelivery>,
    ) -> R,
) -> R {
    crate::task_dispatch::PENDING_PRESENTED_POST_VI_FIELD.with_borrow(|post_vi| {
        crate::task_dispatch::PENDING_PRESENTED_SOURCE_FIELD
            .with_borrow(|source| inspect(post_vi.as_ref(), source.as_ref()))
    })
}

/// The framebuffer line width in pixels (VI_WIDTH, latched from the ROM's
/// `OSViMode.common.width`), or `None` before the first `osViSetMode`. A
/// windowed presenter must use this as the framebuffer read stride rather
/// than assuming a fixed width, or non-320-wide modes present sheared/offset.
pub fn vi_width() -> Option<u32> {
    with_host(|host| host.device_fabric.vi_width())
}

/// The guest-programmed active digital output height in lines, decoded from
/// VI_V_START. `None` before the guest has programmed both the H and V
/// intervals.
///
/// A windowed presenter must size its surface from this rather than assuming
/// a fixed 240, for the same reason it must use [`vi_width`] rather than
/// assuming 320: rows past the programmed output rectangle were never
/// rendered into, so presenting them shows whatever the previous frame or the
/// allocator left in that memory. Measured on WM2000 this is **237**, so a
/// presenter fixed at 240 shows three rows of stale RDRAM along the bottom.
pub fn vi_output_height() -> Option<u32> {
    with_host(|host| host.device_fabric.vi_output_height())
}

/// Install an explicit VI field-duration override for compatibility tests or
/// embedders without IPL state. Production boot uses `configure_tv_type`,
/// allowing live VI timing registers to derive the interval.
pub fn arm_vi_retrace(interval: u64) {
    crate::pi::arm_live_vi(interval)
        .unwrap_or_else(|error| panic!("arm_vi_retrace failed: {error}"));
}

/// Write the VI mode registers an IPL would have left, so the configured
/// television standard derives the field itself, and put the interrupt on the
/// field boundary rather than the reset image's VI_INTR.
///
/// This exists because [`arm_vi_retrace`] clears the typed TV standard, and
/// some subsystems require one: the AI DAC rate traps without an IPL-selected
/// television clock. Embedders with no IPL that still need a running VI *and*
/// a live TV type program the mode instead of overriding the duration --
/// `configure_tv_type` is boot metadata and deliberately schedules no edge
/// before these registers exist. After programming sync, start a stopped
/// beam with the 16-bit type. Preserve the other control bits and any
/// running mode.
///
/// Program a reachable line-zero comparator before enabling scanout.
/// Target one matches line zero in both fields, including interlace.
pub fn program_vi_mode_timing(h_sync: u32, v_sync: u32) {
    assert!(
        crate::pi::write_live_device_mmio(0xFFFF_FFFF_A440_000C, 1),
        "program_vi_mode_timing: VI_INTR register is unmapped"
    );
    assert!(
        crate::pi::write_live_device_mmio(0xFFFF_FFFF_A440_0018, v_sync),
        "program_vi_mode_timing: VI_V_SYNC register is unmapped"
    );
    assert!(
        crate::pi::write_live_device_mmio(0xFFFF_FFFF_A440_001C, h_sync),
        "program_vi_mode_timing: VI_H_SYNC register is unmapped"
    );
    let control = vi_status();
    if control & 3 == 0 {
        assert!(
            crate::pi::write_live_device_mmio(0xFFFF_FFFF_A440_0000, control | 2),
            "program_vi_mode_timing: VI_CTRL register is unmapped"
        );
    }
}

// ---- retrace cadence probe (ROADMAP R5 probe 3) -------------------------
//
// R5's open frontier is whether the guest's VI retrace fires at 60 Hz. The
// game's audio thread produces on every retrace, so an over-delivering ticker
// would explain BOTH R5 symptoms with one cause: static (the ring pegs at its
// cap and drop-oldest skips playback) and the over-speed feel (game logic
// advances too fast). That hypothesis was unfalsifiable because nothing
// measured the rate -- OOT_SWAP_TIMING times the harness's compute, and the
// shell's WaitUntil paces its own PUMP, neither of which is this clock.
//
// The two clocks this separates:
//   - RetraceSchedule::advance fires on GUEST VIRTUAL time and reports every
//     interval crossed (fn64-runtime/src/vi.rs) -- it has no wall-clock notion
//     and cannot self-check.
//   - Wall time only exists host-side. So the correlation lives here, in
//     fn64-abi: fn64-runtime is deliberately wall-clock-free (DESIGN.md §1),
//     and instrumenting it there would break that property for a diagnostic.
//
// Counts only; never gates or paces anything. Report with retrace_cadence().

use std::cell::Cell;
use std::time::Instant;

thread_local! {
    /// Total OS_EVENT_VI ticks the schedule has fired since the first one.
    static RETRACE_TICKS: Cell<u64> = const { Cell::new(0) };
    /// Wall-clock at the FIRST tick -- the baseline every rate is measured
    /// against. Deliberately not process start: arming happens after boot
    /// setup, so process start would dilute the rate with startup time.
    static RETRACE_FIRST: Cell<Option<Instant>> = const { Cell::new(None) };
}

pub(crate) fn reset_for_session() {
    RETRACE_TICKS.with(|c| c.set(0));
    RETRACE_FIRST.with(|f| f.set(None));
}

/// Record `n` retrace ticks as fired. Called from the delivery seam, so it
/// counts what the GUEST actually receives -- not what the schedule computed
/// and not what the host pump requested.
pub(crate) fn note_retrace_ticks(n: u32) {
    if n == 0 {
        return;
    }
    RETRACE_FIRST.with(|f| {
        if f.get().is_none() {
            f.set(Some(Instant::now()));
        }
    });
    RETRACE_TICKS.with(|c| c.set(c.get() + u64::from(n)));
}

/// Observed VI retrace cadence: `(ticks, elapsed_secs, hz)` since the first
/// tick, or `None` before any fired.
///
/// `hz` is the number to read: NTSC wants ~60. Materially above it means the
/// ticker over-delivers and R5 probe 3 is confirmed; at ~60 the cause is
/// elsewhere and probe 3 is REFUTED -- which is worth just as much, since it
/// is currently the leading hypothesis.
///
/// Returns None (not a zeroed struct) before the first tick, so "not armed
/// yet" can never be misread as "0 Hz".
pub fn retrace_cadence() -> Option<(u64, f64, f64)> {
    let first = RETRACE_FIRST.with(Cell::get)?;
    let ticks = RETRACE_TICKS.with(Cell::get);
    let secs = first.elapsed().as_secs_f64();
    // The first tick starts the clock, so it is the baseline, not a sample:
    // N ticks span N-1 intervals. At N=1 there is no interval yet -> 0.0 Hz
    // rather than a divide-by-zero or a fabricated rate.
    let hz = if secs > 0.0 {
        (ticks.saturating_sub(1)) as f64 / secs
    } else {
        0.0
    };
    Some((ticks, secs, hz))
}

#[cfg(test)]
mod retrace_cadence_tests {
    use super::*;

    #[test]
    fn no_ticks_reports_none_rather_than_zero_hz() {
        RETRACE_FIRST.with(|f| f.set(None));
        RETRACE_TICKS.with(|c| c.set(0));
        assert!(
            retrace_cadence().is_none(),
            "before the first tick the probe must say 'no data', never 0 Hz -- \
             an unarmed ticker misread as a stalled one would send R5 chasing a \
             ghost"
        );
    }

    #[test]
    fn ticks_accumulate_and_report_a_rate() {
        RETRACE_FIRST.with(|f| f.set(None));
        RETRACE_TICKS.with(|c| c.set(0));
        note_retrace_ticks(1);
        note_retrace_ticks(3);
        let (ticks, secs, _hz) = retrace_cadence().expect("armed after a tick");
        assert_eq!(ticks, 4, "every fired tick counts, including batched ones");
        assert!(secs >= 0.0);
    }

    #[test]
    fn zero_ticks_does_not_arm_the_baseline() {
        RETRACE_FIRST.with(|f| f.set(None));
        RETRACE_TICKS.with(|c| c.set(0));
        note_retrace_ticks(0);
        assert!(
            retrace_cadence().is_none(),
            "a 0-tick call means the schedule fired nothing; it must not start \
             the clock, or the measured window would begin before any retrace"
        );
    }
}

/// `osViGetCurrentFramebuffer(void) -> void*` -- no arguments; returns the
/// currently-displayed (not next-queued) framebuffer's vram pointer.
/// Function-table slot only (`recomp_overlays.inl:2974`). A pending swap is
/// distinct and does not become current until the next VI interrupt.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osViGetCurrentFramebuffer_recomp(
    _rdram: *mut u8,
    ctx: *mut RecompContext,
) {
    crate::guest_crash::guest_boundary("osViGetCurrentFramebuffer_recomp", || {
        let ctx = unsafe { &mut *ctx };
        let fb = with_executor(|exec| exec.vi().current_framebuffer);
        // Return the SIGN-EXTENDED KSEG0 pointer the game passed to
        // osViSwapBuffer, NOT the bare physical offset: Sched_HandleRetrace
        // compares this `$v0` result `==` against `pendingSwapBuf1->swapBuffer`
        // (funcs_41.c PC 0x800A3288, `bnel $v1, $v0`), and that operand is loaded
        // via `MEM_W` = `*(int32_t*)` -- SIGN-extended, so a KSEG0 fb like
        // 0x803B5000 arrives as 0xFFFFFFFF_803B5000. Returning a zero-extended
        // u32 (0x00000000_803B5000) made `bnel` see them as unequal and the
        // framebuffer-swap chain that drives every frame-2+ swap never advanced
        // (curBuf/pendingSwapBuf1 frozen), stalling boot at exactly 1 swap.
        // `as i32 as u64` reproduces MEM_W's own sign extension. See
        // `RdramAddr::to_kseg0`.
        ctx.r2 = fb.map(|a| a.to_kseg0() as i32 as u64).unwrap_or(0);
    })
}

/// `osViGetNextFramebuffer(void) -> void*` -- returns the most recent pending
/// swap even before V-blank. Function-table slot only
/// (`recomp_overlays.inl:65`).
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osViGetNextFramebuffer_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osViGetNextFramebuffer_recomp", || {
        let ctx = unsafe { &mut *ctx };
        let fb = with_executor(|exec| exec.vi().next_framebuffer);
        // Sign-extended KSEG0 pointer, same reasoning as
        // osViGetCurrentFramebuffer_recomp (MEM_W-compatible sign extension).
        ctx.r2 = fb.map(|a| a.to_kseg0() as i32 as u64).unwrap_or(0);
    })
}

/// `osViGetCurrentLine(void) -> u32` samples the public VI_CURRENT half-line
/// register. In interlaced mode its low bit is the current field number.
///
/// # Safety
/// `ctx` must point to a live writable recompilation context.
#[no_mangle]
pub unsafe extern "C" fn osViGetCurrentLine_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osViGetCurrentLine_recomp", || {
        let ctx = unsafe { &mut *ctx };
        ctx.r2 = u64::from(
            crate::pi::read_live_device_mmio(0xFFFF_FFFF_A440_0010)
                .expect("VI_CURRENT register is not mapped"),
        );
    })
}

/// `osViGetCurrentField(void) -> u32` returns zero for non-interlaced output
/// and the alternating VI field bit for interlaced output.
///
/// # Safety
/// `ctx` must point to a live writable recompilation context.
#[no_mangle]
pub unsafe extern "C" fn osViGetCurrentField_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osViGetCurrentField_recomp", || {
        let ctx = unsafe { &mut *ctx };
        ctx.r2 = u64::from(crate::pi::live_vi_field());
    })
}

/// `osViGetStatus(void) -> u32` reads the live VI status/control register.
///
/// # Safety
/// `ctx` must point to a live writable recompilation context.
#[no_mangle]
pub unsafe extern "C" fn osViGetStatus_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osViGetStatus_recomp", || {
        let ctx = unsafe { &mut *ctx };
        ctx.r2 = u64::from(
            crate::pi::read_live_device_mmio(0xFFFF_FFFF_A440_0000)
                .expect("VI_STATUS register is not mapped"),
        );
    })
}

/// `osViGetCurrentMode(void) -> OSViMode*` returns the mode latched at the
/// last VI interrupt, not a newly queued mode. The pointer retains the same
/// sign-extended KSEG0 representation as the framebuffer query shims.
///
/// # Safety
/// `ctx` must point to a live writable recompilation context.
#[no_mangle]
pub unsafe extern "C" fn osViGetCurrentMode_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osViGetCurrentMode_recomp", || {
        let ctx = unsafe { &mut *ctx };
        let mode = with_executor(|exec| exec.vi().mode_ptr);
        ctx.r2 = mode.map(|pointer| pointer as i32 as u64).unwrap_or(0);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;
    use fn64_render::{FrameStatus, RenderConfig, RenderError, UcodeId};
    use std::sync::{Arc, Mutex};

    struct ViCaptureBackend {
        presentations: Arc<Mutex<Vec<fn64_render::ViPresentation>>>,
    }

    struct ReferencePixelBackend {
        inner: fn64_render_reference::ReferenceBackend,
        frames: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    struct PostViDeliveryBackend {
        pending_post_vi: Option<fn64_render::PresentedPostViField>,
        pending_source: Option<fn64_render::PresentedSourceField>,
        produce_source: bool,
    }

    impl RenderBackend for ViCaptureBackend {
        fn create(&mut self, _cfg: &RenderConfig) -> Result<(), RenderError> {
            Ok(())
        }

        fn observe_non_rdp_write16(
            &mut self,
            _write: fn64_render::NonRdpWrite16,
        ) -> fn64_render::NonRdpWrite16Disposition {
            fn64_render::NonRdpWrite16Disposition::NoRustHiddenSidecar
        }

        fn process_task(
            &mut self,
            _rdram: &mut [u8],
            _rsp_memory: &mut fn64_runtime::RspMemory,
            _task: &fn64_render::OsTask,
            _output_addr: u32,
        ) -> Result<FrameStatus, RenderError> {
            Ok(FrameStatus::Complete)
        }

        fn present(&mut self, request: fn64_render::PresentRequest<'_>) -> Result<(), RenderError> {
            let (presentation, _) = request.into_parts();
            self.presentations.lock().unwrap().push(presentation);
            Ok(())
        }

        fn resize(&mut self, _w: u32, _h: u32) {}

        fn supported_ucodes(&self) -> &[UcodeId] {
            &[]
        }
    }

    impl RawDpcBackend for ViCaptureBackend {}

    impl SettingsSink for ViCaptureBackend {}

    impl RenderBackend for PostViDeliveryBackend {
        fn create(&mut self, _cfg: &RenderConfig) -> Result<(), RenderError> {
            Ok(())
        }

        fn observe_non_rdp_write16(
            &mut self,
            _write: fn64_render::NonRdpWrite16,
        ) -> fn64_render::NonRdpWrite16Disposition {
            fn64_render::NonRdpWrite16Disposition::NoRustHiddenSidecar
        }

        fn process_task(
            &mut self,
            _rdram: &mut [u8],
            _rsp_memory: &mut fn64_runtime::RspMemory,
            _task: &fn64_render::OsTask,
            _output_addr: u32,
        ) -> Result<FrameStatus, RenderError> {
            Ok(FrameStatus::Complete)
        }

        fn present(&mut self, request: fn64_render::PresentRequest<'_>) -> Result<(), RenderError> {
            let (presentation, _) = request.into_parts();
            self.pending_post_vi = Some(fn64_render::PresentedPostViField::rgba8888(
                presentation,
                3,
                2,
                (0_u8..24).collect(),
            )?);
            if self.produce_source {
                let registers = presentation
                    .scanout
                    .registers()
                    .expect("test presentation carries live registers");
                self.pending_source = Some(fn64_render::PresentedSourceField::rgba5551(
                    presentation,
                    registers.origin(),
                    3,
                    2,
                    (24_u8..48).collect(),
                )?);
            }
            Ok(())
        }

        fn take_presented_source_field(&mut self) -> fn64_render::PresentedSourceFieldAvailability {
            self.pending_source.take().map_or(
                fn64_render::PresentedSourceFieldAvailability::Unsupported,
                fn64_render::PresentedSourceFieldAvailability::Ready,
            )
        }

        fn take_presented_post_vi_field(
            &mut self,
        ) -> fn64_render::PresentedPostViFieldAvailability {
            self.pending_post_vi.take().map_or(
                fn64_render::PresentedPostViFieldAvailability::Unsupported,
                fn64_render::PresentedPostViFieldAvailability::Ready,
            )
        }

        fn resize(&mut self, _w: u32, _h: u32) {}

        fn supported_ucodes(&self) -> &[UcodeId] {
            &[]
        }
    }

    impl RawDpcBackend for PostViDeliveryBackend {}

    impl SettingsSink for PostViDeliveryBackend {}

    impl RenderBackend for ReferencePixelBackend {
        fn create(&mut self, cfg: &RenderConfig) -> Result<(), RenderError> {
            self.inner.create(cfg)
        }

        fn observe_non_rdp_write16(
            &mut self,
            write: fn64_render::NonRdpWrite16,
        ) -> fn64_render::NonRdpWrite16Disposition {
            self.inner.observe_non_rdp_write16(write)
        }

        fn process_task(
            &mut self,
            rdram: &mut [u8],
            rsp_memory: &mut fn64_runtime::RspMemory,
            task: &fn64_render::OsTask,
            output_addr: u32,
        ) -> Result<FrameStatus, RenderError> {
            self.inner
                .process_task(rdram, rsp_memory, task, output_addr)
        }

        fn present(&mut self, request: fn64_render::PresentRequest<'_>) -> Result<(), RenderError> {
            self.inner.present(request)?;
            self.frames
                .lock()
                .unwrap()
                .push(self.inner.presented_framebuffer().unwrap().pixels.clone());
            Ok(())
        }

        fn resize(&mut self, width: u32, height: u32) {
            self.inner.resize(width, height);
        }

        fn supported_ucodes(&self) -> &[UcodeId] {
            self.inner.supported_ucodes()
        }
    }

    impl RawDpcBackend for ReferencePixelBackend {}

    impl SettingsSink for ReferencePixelBackend {}

    fn install_vi_capture_backend() -> Arc<Mutex<Vec<fn64_render::ViPresentation>>> {
        let presentations = Arc::new(Mutex::new(Vec::new()));
        crate::test_support::install_test_present_rdram();
        set_render_backend(
            Box::new(ViCaptureBackend {
                presentations: Arc::clone(&presentations),
            }),
            0,
        );
        presentations
    }

    #[test]
    fn abi_moves_one_exact_post_vi_field_from_the_backend_to_the_host() {
        crate::set_render_batch_observation_enabled(true);
        crate::test_support::install_test_present_rdram();
        set_render_backend(
            Box::new(PostViDeliveryBackend {
                pending_post_vi: None,
                pending_source: None,
                produce_source: false,
            }),
            0,
        );
        let mut words = [0_u32; fn64_render::ViScanoutRegisters::WORD_COUNT];
        words[0] = 2;
        words[2] = 3;
        words[9] = 3;
        words[10] = 4;
        let presentation = fn64_render::ViPresentation {
            scanout: fn64_render::ViScanoutState::Registers(
                fn64_render::ViScanoutRegisters::from_words(words),
            ),
            noise_seed: 41,
            ..Default::default()
        };
        let retrace_at = fn64_runtime::EmulatedInstant::new(41);
        crate::task_dispatch::present_render_backend(presentation, retrace_at);

        let observed = inspect_pending_vi_fields(|post_vi, source| {
            assert!(matches!(
                source,
                Some(PresentedSourceFieldDelivery::Unsupported { .. })
            ));
            post_vi.expect("available to the pump").generation()
        });
        let delivery = take_presented_post_vi_field().expect("one retrace retains one delivery");
        assert_eq!(delivery.generation(), observed);
        assert_eq!(delivery.retrace_at(), retrace_at);
        assert_eq!(delivery.stage(), PresentedViFieldStage::PostVi);
        let PresentedPostViFieldDelivery::Ready {
            generation, field, ..
        } = delivery
        else {
            panic!("the backend's post-VI receipt must not become Unsupported")
        };
        assert!(generation.get() > 0);
        assert_eq!(field.presentation(), presentation);
        assert_eq!((field.width(), field.height()), (3, 2));
        assert_eq!(field.rgba8(), (0_u8..24).collect::<Vec<_>>());
        assert!(take_presented_post_vi_field().is_none());
        assert!(matches!(
            take_presented_source_field(),
            Some(PresentedSourceFieldDelivery::Unsupported { retrace_at: edge, .. })
                if edge == retrace_at
        ));
        let mut scanouts = Vec::new();
        crate::drain_vi_scanout_observations(&mut scanouts);
        assert_eq!(scanouts.len(), 1);
        assert_eq!(scanouts[0].retrace_at, retrace_at);
        assert!(!scanouts[0].source_ready);
        assert!(scanouts[0].post_vi_ready);
        assert_eq!(scanouts[0].post_vi_generation, generation.get());
    }

    #[test]
    #[should_panic(
        expected = "present_render_backend: one retrace returned both source and post-VI fields"
    )]
    fn abi_rejects_one_backend_publishing_both_presentation_stages() {
        crate::test_support::install_test_present_rdram();
        set_render_backend(
            Box::new(PostViDeliveryBackend {
                pending_post_vi: None,
                pending_source: None,
                produce_source: true,
            }),
            0,
        );
        let mut words = [0_u32; fn64_render::ViScanoutRegisters::WORD_COUNT];
        words[0] = 2;
        words[1] = 0x1000;
        words[2] = 3;
        words[9] = 3;
        words[10] = 4;
        let presentation = fn64_render::ViPresentation {
            scanout: fn64_render::ViScanoutState::Registers(
                fn64_render::ViScanoutRegisters::from_words(words),
            ),
            noise_seed: 42,
            ..Default::default()
        };
        crate::task_dispatch::present_render_backend(
            presentation,
            fn64_runtime::EmulatedInstant::new(42),
        );
    }

    #[test]
    fn os_vi_scale_shims_latch_mode_relative_fixed_point_registers() {
        crate::test_support::install_complete_render_backend(0);
        let mut rdram = vec![0u8; 0x100];
        let mode = RdramAddr::from_offset(0x20);
        {
            let mut view = fn64_runtime::RdramViewMut::from_storage(&mut rdram);
            view.write_u32(mode.checked_add(4).unwrap(), 2);
            view.write_u32(mode.checked_add(32).unwrap(), 0x1003_0400);
            view.write_u32(mode.checked_add(44).unwrap(), 0x2004_0400);
            view.write_u32(mode.checked_add(64).unwrap(), 0x3005_0400);
        }
        let mut mode_ctx = ctx_zeroed();
        mode_ctx.r4 = u64::from(mode.to_kseg0());
        unsafe { osViSetMode_recomp(rdram.as_mut_ptr(), &mut mode_ctx) };

        let mut x_ctx = ctx_zeroed();
        x_ctx.f12.halves.0 = 0.75;
        unsafe { osViSetXScale_recomp(std::ptr::null_mut(), &mut x_ctx) };

        let mut y_ctx = ctx_zeroed();
        y_ctx.f12.halves.0 = 0.5;
        unsafe { osViSetYScale_recomp(std::ptr::null_mut(), &mut y_ctx) };

        with_executor(|exec| {
            assert_eq!(exec.vi().next_x_scale, Some(0.75));
            assert_eq!(exec.vi().next_y_scale, Some(0.5));
        });
        assert!(crate::pi::write_live_device_mmio(0xFFFF_FFFF_A440_0018, 0));
        assert!(crate::pi::write_live_device_mmio(0xFFFF_FFFF_A440_000C, 0));
        let base_time = with_host(|host| host.device_fabric.now().get());
        arm_vi_retrace(10);
        crate::advance_virtual_time(base_time + 10);
        with_executor(|exec| {
            assert_eq!(exec.vi().x_scale, Some(0.75));
            assert_eq!(exec.vi().y_scale, Some(0.5));
        });
        assert_eq!(
            crate::pi::read_live_device_mmio(0xFFFF_FFFF_A440_0030),
            Some(0x1003_0300)
        );
        assert_eq!(
            crate::pi::read_live_device_mmio(0xFFFF_FFFF_A440_0034),
            Some(0x2004_0200)
        );
    }

    #[test]
    fn os_vi_set_event_marshals_the_public_retrace_divisor() {
        let queue = RdramAddr::from_offset(0x200);
        with_executor(|exec| exec.create_mesg_queue(queue, 1));
        let mut ctx = ctx_with(0xFFFF_FFFF_8000_0200, 0x32, 2);
        unsafe { osViSetEvent_recomp(std::ptr::null_mut(), &mut ctx) };

        with_executor(|exec| {
            assert_eq!(exec.vi().retrace_target, Some((0x200, 0x32)));
            assert_eq!(exec.vi().retrace_count, 2);
            assert!(!exec.deliver_vi_retrace());
            assert_eq!(
                exec.recv_mesg(99, queue, false),
                fn64_runtime::RecvMesgOutcome::WouldBlock
            );
            assert!(!exec.deliver_vi_retrace());
            assert_eq!(
                exec.recv_mesg(99, queue, false),
                fn64_runtime::RecvMesgOutcome::Delivered(0x32)
            );
        });
    }

    #[test]
    fn os_vi_set_mode_stores_mode_ptr_and_swap_buffer_updates_current_framebuffer() {
        crate::test_support::install_complete_render_backend(0);
        let mut rdram = vec![0u8; 0x100];
        let mode = RdramAddr::from_offset(0x20);
        {
            let mut view = fn64_runtime::RdramViewMut::from_storage(&mut rdram);
            view.write_u32(mode.checked_add(4).unwrap(), 0x0000_0002);
            view.write_u32(mode.checked_add(8).unwrap(), 320);
            view.write_u32(mode.checked_add(16).unwrap(), 525);
            view.write_u32(mode.checked_add(28).unwrap(), 0x006c_02ec);
            view.write_u32(mode.checked_add(48).unwrap(), 0x0025_01ff);
            view.write_u32(mode.checked_add(40).unwrap(), 0);
            view.write_u32(mode.checked_add(56).unwrap(), 100);
        }
        let mut ctx = ctx_zeroed();
        ctx.r4 = u64::from(mode.to_kseg0());
        unsafe { osViSetMode_recomp(rdram.as_mut_ptr(), &mut ctx as *mut _) };
        with_executor(|exec| assert_eq!(exec.vi().next_mode_ptr, Some(mode.to_kseg0())));
        let mut mode_ctx = ctx_zeroed();
        unsafe { osViGetCurrentMode_recomp(std::ptr::null_mut(), &mut mode_ctx) };
        assert_eq!(mode_ctx.r2, 0);

        let mut swap_ctx = ctx_zeroed();
        swap_ctx.r4 = 0xFFFF_FFFF_8010_0000;
        unsafe { osViSwapBuffer_recomp(std::ptr::null_mut(), &mut swap_ctx as *mut _) };
        assert_eq!(current_vi_framebuffer(), None);
        assert_eq!(next_vi_framebuffer(), Some(0x10_0000));
        assert_eq!(vi_swap_count(), 1);
        arm_vi_retrace(10);
        crate::advance_virtual_time(10);
        assert_eq!(current_vi_framebuffer(), Some(0x10_0000));
        with_executor(|exec| assert_eq!(exec.vi().mode_ptr, Some(mode.to_kseg0())));
        unsafe { osViGetCurrentMode_recomp(std::ptr::null_mut(), &mut mode_ctx) };
        assert_eq!(mode_ctx.r2, mode.to_kseg0() as i32 as u64);
        with_host(|host| {
            let snapshot = host.device_fabric.snapshot();
            assert_eq!(snapshot.vi_v_sync, 525);
            assert_eq!(snapshot.vi_intr, 100);
            assert_eq!(
                host.device_fabric
                    .read_mmio(MmioAddr::new(0xA440_0004))
                    .unwrap(),
                0x10_0000
            );
        });
    }

    #[test]
    fn programmed_timing_enables_a_stopped_beam_and_preserves_a_running_mode() {
        crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
        for (control, expected) in [(0x40, 0x42), (0x43, 0x43)] {
            assert!(crate::pi::write_live_device_mmio(0xFFFF_FFFF_A440_0000, control));
            program_vi_mode_timing(3093, 525);
            assert_eq!(vi_status(), expected);
            assert_eq!(crate::next_vi_deadline(), Some(1_567_042));
        }
    }

    #[test]
    fn latched_os_vi_mode_arms_the_first_field_interval() {
        crate::test_support::install_complete_render_backend(0);
        let mut rdram = vec![0u8; 0x100];
        let mode = RdramAddr::from_offset(0x20);
        {
            let mut view = fn64_runtime::RdramViewMut::from_storage(&mut rdram);
            view.write_u32(mode.checked_add(4).unwrap(), 0x0000_0002);
            view.write_u32(mode.checked_add(8).unwrap(), 320);
            view.write_u32(mode.checked_add(16).unwrap(), 525);
            view.write_u32(mode.checked_add(20).unwrap(), 3_093);
            view.write_u32(mode.checked_add(40).unwrap(), 0x280);
            view.write_u32(mode.checked_add(56).unwrap(), 100);
        }

        let bootstrap = crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
        assert_eq!(bootstrap, None);
        let mut mode_ctx = ctx_zeroed();
        mode_ctx.r4 = u64::from(mode.to_kseg0());
        unsafe { osViSetMode_recomp(rdram.as_mut_ptr(), &mut mode_ctx) };

        let programmed = crate::vi_field_interval().expect("VI mode must arm timing");
        let first_offset = fn64_runtime::TvType::Ntsc
            .programmed_field_cycles(3_093, 525)
            .unwrap()
            .checked_mul(50)
            .unwrap()
            .div_ceil(263);
        assert_eq!(crate::next_vi_deadline(), Some(first_offset));
        assert_eq!(
            crate::pi::read_live_device_mmio(0xFFFF_FFFF_A440_000C),
            Some(100)
        );
        assert_eq!(
            crate::pi::read_live_device_mmio(0xFFFF_FFFF_A440_0004),
            Some(0x280)
        );
        crate::advance_virtual_time(first_offset);
        assert_eq!(
            crate::next_vi_deadline(),
            Some(first_offset.checked_add(programmed).unwrap())
        );
        assert_eq!(
            crate::vi_field_interval(),
            fn64_runtime::TvType::Ntsc.programmed_field_cycles(3_093, 525)
        );
        assert_eq!(crate::configured_tv_type(), fn64_runtime::TvType::Ntsc);
    }

    #[test]
    fn os_vi_mode_alternates_both_public_field_images_and_offsets_framebuffer_origin() {
        crate::test_support::install_complete_render_backend(0);
        let mut rdram = vec![0u8; 0x100];
        let mode = RdramAddr::from_offset(0x20);
        {
            let mut view = fn64_runtime::RdramViewMut::from_storage(&mut rdram);
            view.write_u32(mode.checked_add(4).unwrap(), 0x42);
            view.write_u32(mode.checked_add(8).unwrap(), 320);
            view.write_u32(mode.checked_add(16).unwrap(), 524);
            view.write_u32(mode.checked_add(28).unwrap(), 0x006c_02ec);
            for (offset, value) in [
                (40, 0x20),
                (44, 0x111),
                (48, 0x0025_01ff),
                (52, 0x133),
                (56, 1),
                (60, 0x80),
                (64, 0x211),
                (68, 0x0026_0200),
                (72, 0x233),
                (76, 1),
            ] {
                view.write_u32(mode.checked_add(offset).unwrap(), value);
            }
        }

        assert!(crate::pi::write_live_device_mmio(0xFFFF_FFFF_A440_0018, 0));
        assert!(crate::pi::write_live_device_mmio(0xFFFF_FFFF_A440_000C, 0));
        let base_time = with_host(|host| host.device_fabric.now().get());
        arm_vi_retrace(10);

        let mut mode_ctx = ctx_zeroed();
        mode_ctx.r4 = u64::from(mode.to_kseg0());
        unsafe { osViSetMode_recomp(rdram.as_mut_ptr(), &mut mode_ctx) };
        let mut swap_ctx = ctx_zeroed();
        swap_ctx.r4 = 0xFFFF_FFFF_8000_1000;
        unsafe { osViSwapBuffer_recomp(std::ptr::null_mut(), &mut swap_ctx) };

        crate::advance_virtual_time(base_time + 10);
        assert_eq!(crate::pi::live_vi_field(), 1);
        for (address, expected) in [
            (0xFFFF_FFFF_A440_0004, 0x1080),
            (0xFFFF_FFFF_A440_0034, 0x211),
            (0xFFFF_FFFF_A440_0028, 0x0026_0200),
            (0xFFFF_FFFF_A440_002C, 0x233),
        ] {
            assert_eq!(crate::pi::read_live_device_mmio(address), Some(expected));
        }

        crate::advance_virtual_time(base_time + 20);
        assert_eq!(crate::pi::live_vi_field(), 0);
        for (address, expected) in [
            (0xFFFF_FFFF_A440_0004, 0x1020),
            (0xFFFF_FFFF_A440_0034, 0x111),
            (0xFFFF_FFFF_A440_0028, 0x0025_01ff),
            (0xFFFF_FFFF_A440_002C, 0x133),
        ] {
            assert_eq!(crate::pi::read_live_device_mmio(address), Some(expected));
        }
    }

    #[test]
    fn os_vi_query_shims_report_live_status_line_and_interlaced_field() {
        crate::test_support::install_complete_render_backend(0);
        let base = with_host(|host| host.device_fabric.now().get());
        assert!(crate::pi::write_live_device_mmio(
            0xFFFF_FFFF_A440_0000,
            1 << 6
        ));
        assert!(crate::pi::write_live_device_mmio(
            0xFFFF_FFFF_A440_0018,
            524
        ));
        arm_vi_retrace(1_000);

        let mut ctx = ctx_zeroed();
        unsafe { osViGetStatus_recomp(std::ptr::null_mut(), &mut ctx) };
        assert_eq!(ctx.r2, 1 << 6);
        assert_eq!(vi_status(), 1 << 6);
        assert!(vi_blanked(), "pixel type zero must blank host presentation");
        assert!(crate::pi::write_live_device_mmio(
            0xFFFF_FFFF_A440_0000,
            (1 << 6) | 2
        ));
        assert!(
            !vi_blanked(),
            "RGBA16 must remain eligible for presentation"
        );
        unsafe { osViGetCurrentField_recomp(std::ptr::null_mut(), &mut ctx) };
        assert_eq!(ctx.r2, 0);
        unsafe { osViGetCurrentLine_recomp(std::ptr::null_mut(), &mut ctx) };
        assert_eq!(ctx.r2, 0);

        crate::advance_virtual_time(base + 1_000);
        unsafe { osViGetCurrentField_recomp(std::ptr::null_mut(), &mut ctx) };
        assert_eq!(ctx.r2, 1);
        unsafe { osViGetCurrentLine_recomp(std::ptr::null_mut(), &mut ctx) };
        assert_eq!(ctx.r2, 1);
    }

    #[test]
    fn os_vi_special_features_mutate_queued_control_and_latch_at_retrace() {
        crate::test_support::install_complete_render_backend(0x100);
        let mut rdram = vec![0u8; 0x100];
        let mode = RdramAddr::from_offset(0x20);
        {
            let mut view = fn64_runtime::RdramViewMut::from_storage(&mut rdram);
            view.write_u32(mode.checked_add(4).unwrap(), 0x0000_0002);
            view.write_u32(mode.checked_add(8).unwrap(), 320);
            view.write_u32(mode.checked_add(16).unwrap(), 525);
            view.write_u32(mode.checked_add(40).unwrap(), 0x0022_2000);
            view.write_u32(mode.checked_add(56).unwrap(), 100);
        }
        let mut mode_ctx = ctx_zeroed();
        mode_ctx.r4 = u64::from(mode.to_kseg0());
        unsafe { osViSetMode_recomp(rdram.as_mut_ptr(), &mut mode_ctx) };

        let mut features_ctx = ctx_zeroed();
        features_ctx.r4 = 0x55;
        unsafe { osViSetSpecialFeatures_recomp(std::ptr::null_mut(), &mut features_ctx) };
        let mut status_ctx = ctx_zeroed();
        unsafe { osViGetStatus_recomp(std::ptr::null_mut(), &mut status_ctx) };
        assert_eq!(
            status_ctx.r2, 2,
            "a dormant VI accepts the first mode's common image immediately"
        );

        let base = with_host(|host| host.device_fabric.now().get());
        arm_vi_retrace(10);
        crate::advance_virtual_time(base + 10);
        unsafe { osViGetStatus_recomp(std::ptr::null_mut(), &mut status_ctx) };
        assert_eq!(status_ctx.r2, 0x0001_001e);

        features_ctx.r4 = 0xaa;
        unsafe { osViSetSpecialFeatures_recomp(std::ptr::null_mut(), &mut features_ctx) };
        unsafe { osViGetStatus_recomp(std::ptr::null_mut(), &mut status_ctx) };
        assert_eq!(status_ctx.r2, 0x0001_001e);
        crate::advance_virtual_time(base + 20);
        unsafe { osViGetStatus_recomp(std::ptr::null_mut(), &mut status_ctx) };
        assert_eq!(status_ctx.r2, 0x0000_0002);
    }

    #[test]
    fn vi_swap_and_black_transitions_present_typed_vi_state_at_vblank() {
        use fn64_render::{FrameStatus, RenderConfig, RenderError, UcodeId};
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::{Arc, Mutex};

        struct CountingBackend {
            presents: Arc<AtomicU32>,
            last_blanked: Arc<AtomicU32>,
            last_fade: Arc<AtomicU32>,
            last_repeat_line: Arc<AtomicU32>,
            last_scanout: Arc<Mutex<Option<fn64_render::ViScanoutState>>>,
        }

        impl RenderBackend for CountingBackend {
            fn create(&mut self, _cfg: &RenderConfig) -> Result<(), RenderError> {
                Ok(())
            }

            fn observe_non_rdp_write16(
                &mut self,
                _write: fn64_render::NonRdpWrite16,
            ) -> fn64_render::NonRdpWrite16Disposition {
                fn64_render::NonRdpWrite16Disposition::NoRustHiddenSidecar
            }

            fn process_task(
                &mut self,
                _rdram: &mut [u8],
                _rsp_memory: &mut fn64_runtime::RspMemory,
                _task: &fn64_render::OsTask,
                _output_addr: u32,
            ) -> Result<FrameStatus, RenderError> {
                Ok(FrameStatus::Complete)
            }

            fn present(
                &mut self,
                request: fn64_render::PresentRequest<'_>,
            ) -> Result<(), RenderError> {
                let (vi, _) = request.into_parts();
                self.last_blanked
                    .store(u32::from(vi.blanked), Ordering::SeqCst);
                self.last_fade
                    .store(vi.fade.map_or(u32::MAX, u32::from), Ordering::SeqCst);
                self.last_repeat_line
                    .store(u32::from(vi.repeat_line), Ordering::SeqCst);
                *self.last_scanout.lock().unwrap() = Some(vi.scanout);
                self.presents.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }

            fn resize(&mut self, _w: u32, _h: u32) {}

            fn supported_ucodes(&self) -> &[UcodeId] {
                &[]
            }
        }

        impl RawDpcBackend for CountingBackend {}

        impl SettingsSink for CountingBackend {}

        let presents = Arc::new(AtomicU32::new(0));
        let last_blanked = Arc::new(AtomicU32::new(0));
        let last_fade = Arc::new(AtomicU32::new(u32::MAX));
        let last_repeat_line = Arc::new(AtomicU32::new(0));
        let last_scanout = Arc::new(Mutex::new(None));
        crate::test_support::install_test_present_rdram();
        set_render_backend(
            Box::new(CountingBackend {
                presents: Arc::clone(&presents),
                last_blanked: Arc::clone(&last_blanked),
                last_fade: Arc::clone(&last_fade),
                last_repeat_line: Arc::clone(&last_repeat_line),
                last_scanout: Arc::clone(&last_scanout),
            }),
            0,
        );

        let mut rdram = vec![0u8; 0x100];
        let mode = RdramAddr::from_offset(0x20);
        {
            let mut view = fn64_runtime::RdramViewMut::from_storage(&mut rdram);
            view.write_u32(mode.checked_add(4).unwrap(), 2);
            view.write_u32(mode.checked_add(8).unwrap(), 320);
            view.write_u32(mode.checked_add(12).unwrap(), 0x03e5_2239);
            view.write_u32(mode.checked_add(16).unwrap(), 525);
            view.write_u32(mode.checked_add(20).unwrap(), 3093);
            view.write_u32(mode.checked_add(24).unwrap(), 0x0c15_0c15);
            view.write_u32(mode.checked_add(28).unwrap(), 0x006c_02ec);
            view.write_u32(mode.checked_add(32).unwrap(), 0x0100_0400);
            view.write_u32(mode.checked_add(40).unwrap(), 0x80);
            view.write_u32(mode.checked_add(44).unwrap(), 0x0200_0400);
            view.write_u32(mode.checked_add(48).unwrap(), 0x0025_01ff);
            view.write_u32(mode.checked_add(52).unwrap(), 0x000e_0204);
            view.write_u32(mode.checked_add(56).unwrap(), 100);
            view.write_u32(mode.checked_add(64).unwrap(), 0x0300_0400);
        }
        let mut mode_ctx = ctx_zeroed();
        mode_ctx.r4 = u64::from(mode.to_kseg0());
        unsafe { osViSetMode_recomp(rdram.as_mut_ptr(), &mut mode_ctx) };

        let mut ctx = ctx_zeroed();
        ctx.r4 = 0x8010_0000;
        unsafe { osViSwapBuffer_recomp(std::ptr::null_mut(), &mut ctx as *mut _) };

        assert_eq!(presents.load(Ordering::SeqCst), 0);
        let base = with_host(|host| host.device_fabric.now().get());
        arm_vi_retrace(10);
        let first_edge = crate::next_vi_deadline().expect("armed VI must own an interrupt edge");
        crate::advance_virtual_time(first_edge);
        assert_eq!(presents.load(Ordering::SeqCst), 1);
        assert_eq!(last_blanked.load(Ordering::SeqCst), 0);
        assert!(!vi_blanked());
        let scanout = last_scanout.lock().unwrap().unwrap();
        let registers = scanout.registers().unwrap();
        assert_eq!(
            registers.words(),
            [
                2,
                0x0010_0080,
                320,
                100,
                104,
                0x03e5_2239,
                525,
                3093,
                0x0c15_0c15,
                0x006c_02ec,
                0x0025_01ff,
                0x000e_0204,
                0x0100_0400,
                0x0200_0400,
            ]
        );
        let resample = registers.resample();
        assert_eq!(resample.x.step_u2_10(), 0x400);
        assert_eq!(resample.x.offset_u2_10(), 0x100);
        assert_eq!(resample.y.step_u2_10(), 0x400);
        assert_eq!(resample.y.offset_u2_10(), 0x200);
        assert_eq!(resample.field, fn64_render::ViScanoutField::Progressive);
        let active_window = registers.active_window().unwrap();
        assert_eq!(active_window.horizontal_register(), 0x006c_02ec);
        assert_eq!(active_window.vertical_register(), 0x0025_01ff);
        assert_eq!(
            (active_window.output_width(), active_window.output_height()),
            (640, 237)
        );

        ctx.r4 = 1;
        unsafe { osViBlack_recomp(std::ptr::null_mut(), &mut ctx) };
        crate::advance_virtual_time(base + 20);
        assert_eq!(presents.load(Ordering::SeqCst), 2);
        assert_eq!(last_blanked.load(Ordering::SeqCst), 1);
        assert!(vi_blanked());

        ctx.r4 = 0;
        unsafe { osViBlack_recomp(std::ptr::null_mut(), &mut ctx) };
        crate::advance_virtual_time(base + 30);
        assert_eq!(presents.load(Ordering::SeqCst), 3);
        assert_eq!(last_blanked.load(Ordering::SeqCst), 0);
        assert!(!vi_blanked());

        ctx.r4 = 1;
        ctx.r5 = 0x0200;
        unsafe { osViFade_recomp(std::ptr::null_mut(), &mut ctx) };
        crate::advance_virtual_time(base + 40);
        assert_eq!(presents.load(Ordering::SeqCst), 4);
        assert_eq!(last_fade.load(Ordering::SeqCst), 0x0200);

        ctx.r4 = 0;
        ctx.r5 = 0;
        unsafe { osViFade_recomp(std::ptr::null_mut(), &mut ctx) };
        crate::advance_virtual_time(base + 50);
        assert_eq!(presents.load(Ordering::SeqCst), 5);
        assert_eq!(last_fade.load(Ordering::SeqCst), u32::MAX);

        ctx.r4 = 1;
        unsafe { osViRepeatLine_recomp(std::ptr::null_mut(), &mut ctx) };
        crate::advance_virtual_time(base + 60);
        assert_eq!(presents.load(Ordering::SeqCst), 6);
        assert_eq!(last_repeat_line.load(Ordering::SeqCst), 1);
        assert_eq!(last_render_error(), None);
    }

    #[test]
    fn batched_retraces_present_each_interlaced_field_at_its_deadline() {
        let presentations = install_vi_capture_backend();

        let mut rdram = vec![0u8; 0x100];
        let mode = RdramAddr::from_offset(0x20);
        {
            let mut view = fn64_runtime::RdramViewMut::from_storage(&mut rdram);
            view.write_u32(mode.checked_add(4).unwrap(), 2 | (1 << 6));
            view.write_u32(mode.checked_add(8).unwrap(), 320);
            view.write_u32(mode.checked_add(16).unwrap(), 524);
            view.write_u32(mode.checked_add(28).unwrap(), 0x006c_02ec);
            view.write_u32(mode.checked_add(32).unwrap(), 0x0100_0400);
            view.write_u32(mode.checked_add(40).unwrap(), 0x20);
            view.write_u32(mode.checked_add(44).unwrap(), 0x0200_0400);
            view.write_u32(mode.checked_add(48).unwrap(), 0x0026_0200);
            view.write_u32(mode.checked_add(56).unwrap(), 1);
            view.write_u32(mode.checked_add(76).unwrap(), 1);
            view.write_u32(mode.checked_add(60).unwrap(), 0x40);
            view.write_u32(mode.checked_add(64).unwrap(), 0x0300_0400);
            view.write_u32(mode.checked_add(68).unwrap(), 0x0025_01ff);
        }
        let mut mode_ctx = ctx_zeroed();
        mode_ctx.r4 = u64::from(mode.to_kseg0());
        unsafe { osViSetMode_recomp(rdram.as_mut_ptr(), &mut mode_ctx) };

        let mut swap_ctx = ctx_zeroed();
        swap_ctx.r4 = 0x8010_0000;
        unsafe { osViSwapBuffer_recomp(std::ptr::null_mut(), &mut swap_ctx) };

        let base = with_host(|host| host.device_fabric.now().get());
        arm_vi_retrace(10);
        crate::advance_virtual_time(base + 40);

        let captured = presentations.lock().unwrap();
        assert_eq!(captured.len(), 4);
        assert_eq!(captured[0].noise_seed, base + 10);
        let first = captured[0].scanout.registers().unwrap();
        assert_eq!(first.origin(), 0x0010_0040);
        assert_eq!(first.words()[4], 1);
        assert_eq!(
            first.active_window().unwrap().vertical_register(),
            0x0025_01ff
        );
        assert_eq!(first.y_scale_register(), 0x0300_0400);
        assert_eq!(
            first.resample().field,
            fn64_render::ViScanoutField::InterlacedOdd
        );
        assert_eq!(captured[1].noise_seed, base + 20);
        let second = captured[1].scanout.registers().unwrap();
        assert_eq!(second.origin(), 0x0010_0020);
        assert_eq!(second.words()[4], 0);
        assert_eq!(
            second.active_window().unwrap().vertical_register(),
            0x0026_0200
        );
        assert_eq!(second.y_scale_register(), 0x0200_0400);
        assert_eq!(
            second.resample().field,
            fn64_render::ViScanoutField::InterlacedEven
        );
        assert_eq!(captured[2].noise_seed, base + 30);
        assert_eq!(captured[2].scanout, captured[0].scanout);
        assert_eq!(captured[3].noise_seed, base + 40);
        assert_eq!(captured[3].scanout, captured[1].scanout);
        let delivery = take_presented_source_field().expect("latest retrace retains a delivery");
        assert_eq!(
            delivery.retrace_at(),
            fn64_runtime::EmulatedInstant::new(base + 40),
            "the delivered source identity retains its exact typed VI edge"
        );
        let latest = take_presented_post_vi_field().unwrap();
        assert_eq!(latest.retrace_at(), delivery.retrace_at());
        assert_eq!(latest.generation().get(), 4);
        drop(captured);

        assert_eq!(
            crate::pi::read_live_device_mmio(0xFFFF_FFFF_A440_0004),
            Some(0x0010_0020)
        );
        assert_eq!(
            crate::pi::read_live_device_mmio(0xFFFF_FFFF_A440_0010),
            Some(0)
        );
        assert_eq!(
            crate::pi::read_live_device_mmio(0xFFFF_FFFF_A440_0028),
            Some(0x0026_0200)
        );
        assert_eq!(
            crate::pi::read_live_device_mmio(0xFFFF_FFFF_A440_0034),
            Some(0x0200_0400)
        );

        // Even VI_INTR on an interlaced beam fires a line early on odd fields.
        for offset in [56, 76] {
            fn64_runtime::RdramViewMut::from_storage(&mut rdram)
                .write_u32(mode.checked_add(offset).unwrap(), 2);
        }
        unsafe { osViSetMode_recomp(rdram.as_mut_ptr(), &mut mode_ctx) };
        arm_vi_retrace(1_564_063);
        let mut edges = Vec::new();
        for i in 1..=10 {
            let edge = crate::next_vi_deadline().unwrap();
            crate::advance_virtual_time(edge);
            let post = take_presented_post_vi_field().unwrap();
            assert_eq!(post.retrace_at().get(), edge);
            assert_eq!(post.generation().get(), latest.generation().get() + i);
            edges.push(edge);
        }
        for pair in edges.windows(3).skip(1) {
            assert_eq!(pair[2] - pair[0], 2 * 1_564_063);
            assert!(matches!(pair[1] - pair[0], 1_570_011 | 1_558_115));
        }
    }

    #[test]
    fn vi_unpopulated_origin_blanks_only_the_affected_retrace() {
        let presentations = install_vi_capture_backend();
        for (index, value) in [
            (0, 0x302),
            (2, 320),
            (9, 640),
            (10, 480),
            (12, 512),
            (13, 1024),
        ] {
            assert!(crate::pi::write_live_device_mmio(
                0xffff_ffff_a440_0000 + 4 * index,
                value
            ));
        }
        let base = with_host(|host| host.device_fabric.now().get());
        arm_vi_retrace(10);
        for (tick, origin) in [(1, 0x0080_0000), (2, 0x0000_1000)] {
            assert!(crate::pi::write_live_device_mmio(
                0xffff_ffff_a440_0004,
                origin
            ));
            crate::advance_virtual_time(base + 10 * tick);
        }
        let fields = presentations.lock().unwrap();
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].scanout.registers().unwrap().origin(), 0x0080_0000);
        assert!(fields[0].blanked);
        assert!(!fields[1].blanked);
    }

    #[test]
    fn vi_odd_rgba16_origin_masks_bit_zero_at_scanout_and_preserves_register_readback() {
        let presentations = install_vi_capture_backend();
        for (index, value) in [
            (0, 0x311e),
            (1, 0x0000_027f),
            (2, 320),
            (3, 1),
            (6, 0x20d),
            (7, 0xc15),
            (9, 0),
            (10, 0x0025_01ff),
            (12, 0x200),
            (13, 0x400),
        ] {
            assert!(crate::pi::write_live_device_mmio(
                0xffff_ffff_a440_0000 + 4 * index,
                value
            ));
        }
        assert_eq!(
            crate::pi::read_live_device_mmio(0xffff_ffff_a440_0004),
            Some(0x0000_027f)
        );
        let base = with_host(|host| host.device_fabric.now().get());
        arm_vi_retrace(10);
        // Inactive H_START window does not fetch and keeps the raw odd origin.
        crate::advance_virtual_time(base + 10);
        // Opening H_START with odd RGBA16 origin masks bit 0 only for scanout.
        assert!(crate::pi::write_live_device_mmio(
            0xffff_ffff_a440_0024,
            0x006c_02ec
        ));
        crate::advance_virtual_time(base + 20);
        assert_eq!(
            crate::pi::read_live_device_mmio(0xffff_ffff_a440_0004),
            Some(0x0000_027f)
        );
        // Next field with aligned origin presents unmodified.
        assert!(crate::pi::write_live_device_mmio(
            0xffff_ffff_a440_0004,
            0x0020_0280
        ));
        crate::advance_virtual_time(base + 30);

        let fields = presentations.lock().unwrap();
        assert_eq!(fields.len(), 3);
        assert_eq!(fields[0].scanout.registers().unwrap().origin(), 0x0000_027f);
        assert!(!fields[0].blanked);
        assert_eq!(fields[1].scanout.registers().unwrap().origin(), 0x0000_027e);
        assert!(!fields[1].blanked);
        assert_eq!(fields[2].scanout.registers().unwrap().origin(), 0x0020_0280);
        assert!(!fields[2].blanked);
    }

    #[test]
    fn raw_mmio_odd_rgba16_origin_scans_from_halfword_floor_without_panicking() {
        const ALIGNED_ORIGIN: u32 = 0x27e;
        const ODD_ORIGIN: u32 = 0x27f;
        let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
        {
            let mut view = fn64_runtime::RdramViewMut::from_storage(&mut rdram);
            for (index, pixel) in [0xf801u16, 0x07c1, 0x003f, 0xffff].into_iter().enumerate() {
                view.write_u16(RdramAddr::from_offset(ALIGNED_ORIGIN + index as u32 * 2), pixel);
            }
        }

        let frames = Arc::new(Mutex::new(Vec::new()));
        let mut inner = fn64_render_reference::ReferenceBackend::new();
        inner.create(&RenderConfig::ntsc(2, 1)).unwrap();
        set_render_backend(
            Box::new(ReferencePixelBackend {
                inner,
                frames: Arc::clone(&frames),
            }),
            rdram.len(),
        );
        with_host(|host| {
            host.runtime_rdram = rdram.as_mut_ptr();
            host.runtime_rdram_len = rdram.len();
        });

        for (index, value) in [
            0x302,
            ODD_ORIGIN,
            2,
            0,
            0,
            0,
            0,
            0,
            0,
            (100 << 16) | 102,
            (20 << 16) | 22,
            0,
            0x400,
            0x400,
        ]
        .into_iter()
        .enumerate()
        {
            if index == 4 {
                continue;
            }
            assert!(crate::pi::write_live_device_mmio(
                0xFFFF_FFFF_A440_0000 + index as u64 * 4,
                value,
            ));
        }

        let base = with_host(|host| host.device_fabric.now().get());
        arm_vi_retrace(10);
        crate::advance_virtual_time(base + 10);

        assert_eq!(
            crate::pi::read_live_device_mmio(0xFFFF_FFFF_A440_0004),
            Some(ODD_ORIGIN)
        );
        let captured = frames.lock().unwrap();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0], [255, 0, 0, 255, 0, 255, 0, 255]);
        drop(captured);
        with_host(|host| *host = HostState::default());
    }

    #[test]
    fn raw_mmio_vi_image_and_seed_cross_each_progressive_retrace_without_an_os_vi_mode() {
        let presentations = install_vi_capture_backend();
        let expected = [
            3,
            0x0012_3456,
            320,
            0,
            0,
            0x03e5_2239,
            525,
            3093,
            0x0c15_0c15,
            0xfc6c_f2ec,
            0xfc25_f1ff,
            0x000e_0204,
            0xf100_f400,
            0xf200_f400,
        ];
        for (index, value) in expected.into_iter().enumerate() {
            if index == 4 {
                continue;
            }
            let address = 0xFFFF_FFFF_A440_0000
                + u64::try_from(index).expect("VI register index exceeds u64") * 4;
            assert!(crate::pi::write_live_device_mmio(address, value));
        }

        let base = with_host(|host| host.device_fabric.now().get());
        arm_vi_retrace(10);
        crate::advance_virtual_time(base + 20);

        let captured = presentations.lock().unwrap();
        assert_eq!(captured.len(), 2);
        assert_eq!(captured[0].noise_seed, base + 10);
        assert_eq!(captured[1].noise_seed, base + 20);
        assert!(!captured[0].blanked);
        let registers = captured[0].scanout.registers().unwrap();
        assert_eq!(registers.words(), expected);
        assert_eq!(captured[1].scanout.registers().unwrap(), registers);
        assert_eq!(registers.active_window().unwrap().output_width(), 640);
        assert_eq!(registers.active_window().unwrap().output_height(), 237);
        assert_eq!(registers.resample().x.offset_u2_10(), 0x100);
        assert_eq!(registers.resample().x.step_u2_10(), 0x400);
        assert_eq!(registers.resample().y.offset_u2_10(), 0x200);
        assert_eq!(registers.resample().y.step_u2_10(), 0x400);
    }

    #[test]
    fn raw_mmio_retrace_rereads_live_origin_bytes_without_a_graphics_task() {
        const ORIGIN: u32 = 0x120;
        let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
        {
            let mut view = fn64_runtime::RdramViewMut::from_storage(&mut rdram);
            for (index, pixel) in [
                0xf801u16, 0x07c1, 0xf83f, 0xffc1, 0x003f, 0xffff, 0x0001, 0x07ff,
            ]
            .into_iter()
            .enumerate()
            {
                view.write_u16(RdramAddr::from_offset(ORIGIN + index as u32 * 2), pixel);
            }
        }

        let frames = Arc::new(Mutex::new(Vec::new()));
        let mut inner = fn64_render_reference::ReferenceBackend::new();
        inner.create(&RenderConfig::ntsc(4, 2)).unwrap();
        set_render_backend(
            Box::new(ReferencePixelBackend {
                inner,
                frames: Arc::clone(&frames),
            }),
            rdram.len(),
        );
        with_host(|host| {
            host.runtime_rdram = rdram.as_mut_ptr();
            host.runtime_rdram_len = rdram.len();
        });

        for (index, value) in [
            0x302,
            ORIGIN,
            0xf000_0004,
            0,
            0,
            0,
            0,
            0,
            0,
            (100 << 16) | 102,
            (20 << 16) | 24,
            0,
            0x400,
            0x400,
        ]
        .into_iter()
        .enumerate()
        {
            if index == 4 {
                continue;
            }
            assert!(crate::pi::write_live_device_mmio(
                0xFFFF_FFFF_A440_0000 + index as u64 * 4,
                value,
            ));
        }

        let base = with_host(|host| host.device_fabric.now().get());
        arm_vi_retrace(10);
        crate::advance_virtual_time(base + 10);
        fn64_runtime::RdramViewMut::from_storage(&mut rdram)
            .write_u16(RdramAddr::from_offset(ORIGIN), 0x07ff);
        crate::advance_virtual_time(base + 20);

        let captured = frames.lock().unwrap();
        assert_eq!(captured.len(), 2);
        assert_eq!(
            captured[0],
            [255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,]
        );
        assert_eq!(&captured[1][..4], &[0, 255, 255, 255]);
        drop(captured);
        with_host(|host| *host = HostState::default());
    }

    #[test]
    fn interlaced_odd_field_to_progressive_transition_presents_progressively() {
        let presentations = install_vi_capture_backend();
        // Program interlaced VI (SERRATE=1, VI_V_SYNC=524 even) so odd fields
        // carry `VI_CURRENT & 1 == 1`.
        for (offset, value) in [
            (0x00u64, 2 | (1 << 6)),
            (0x04, 0x0010_0000),
            (0x08, 320),
            (0x0c, 0),
            (0x18, 524),
            (0x24, 0x006c_02ec),
            (0x28, 0x0025_01ff),
            (0x30, 0x0000_0400),
            (0x34, 0x0000_0400),
        ] {
            assert!(crate::pi::write_live_device_mmio(
                0xFFFF_FFFF_A440_0000 + offset,
                value,
            ));
        }

        let base = with_host(|host| host.device_fabric.now().get());
        arm_vi_retrace(10);
        // First retrace lands on an odd interlaced field (`VI_CURRENT & 1 == 1`).
        crate::advance_virtual_time(base + 10);
        {
            let captured = presentations.lock().unwrap();
            assert_eq!(captured.len(), 1);
            let regs = captured[0].scanout.registers().unwrap();
            assert_eq!(regs.words()[4] & 1, 1);
            assert_eq!(
                regs.resample().field,
                fn64_render::ViScanoutField::InterlacedOdd
            );
        }

        // Guest clears `VI_CTRL.SERRATE` while `VI_V_SYNC` is still even (524)
        // on the odd field, simulating a non-atomic interlaced -> progressive
        // mode switch before the next retrace.
        assert!(crate::pi::write_live_device_mmio(0xFFFF_FFFF_A440_0000, 2));
        let regs_mid = with_host(|host| crate::pi::read_vi_scanout_registers(&mut host.device_fabric));
        assert_eq!(regs_mid.words()[4] & 1, 1);
        assert_eq!(
            regs_mid.resample().field,
            fn64_render::ViScanoutField::Progressive
        );

        // Next odd retrace with SERRATE=0 and even VI_V_SYNC presents
        // progressively without panicking.
        crate::advance_virtual_time(base + 30);
        let captured = presentations.lock().unwrap();
        assert_eq!(captured.len(), 3);
        let odd_progressive = captured[2].scanout.registers().unwrap();
        assert_eq!(odd_progressive.words()[4] & 1, 1);
        assert_eq!(
            odd_progressive.resample().field,
            fn64_render::ViScanoutField::Progressive
        );
        assert_eq!(last_render_error(), None);
        drop(captured);
        with_host(|host| *host = HostState::default());
    }
}
