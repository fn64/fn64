use super::*;
use crate::task_dispatch::{
    executor_split_enabled, note_executor_split, EXECUTOR_CALLS, EXECUTOR_NS, EXEC_DEVTIME_NS,
    EXEC_MIRROR_CALLS, EXEC_MIRROR_NS, EXEC_RESUME_NS,
};

// ---------------------------------------------------------------------
// Host-facing (non-`_recomp`) helpers.
// ---------------------------------------------------------------------

pub use simulation_digest::{
    simulation_state_digest, SimulationStateDigest, SimulationStateDigestError,
};

/// Host-side entry point for injecting an external (SI/PI/VI-style)
/// completion into the executor -- not a `_recomp` shim.
pub fn inject_external_event(event: ExternalEvent) {
    crate::guest_crash::panic_on_crash(try_inject_external_event(event));
}

/// [`inject_external_event`], refused once the session has crashed.
pub fn try_inject_external_event(event: ExternalEvent) -> Result<(), GuestCrashReport> {
    crate::guest_crash::ensure_running()?;
    with_executor(|exec| exec.inject_event(event));
    Ok(())
}

/// Read the bounded, diagnostic-only census owned by the executor's sole
/// coroutine resume/yield boundary. The explicit `Unarmed` result prevents a
/// caller from presenting absent instrumentation as zero work.
pub fn executor_yield_census_snapshot() -> fn64_runtime::ExecutorYieldCensusSnapshot {
    with_executor(|exec| exec.yield_census_snapshot())
}

/// Allocation-free aggregate read for the shell's per-pump fast/slow split.
/// `None` is deliberately distinct from a zero-filled counter set.
pub fn executor_yield_census_totals() -> Option<fn64_runtime::ExecutorYieldCensusTotals> {
    with_executor(|exec| exec.yield_census_totals())
}

/// Check the independent gate without taking an aggregate counter snapshot.
pub fn executor_yield_census_armed() -> bool {
    with_executor(|exec| exec.yield_census_armed())
}

/// Device events committed by one host virtual-time advance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VirtualTimeAdvance {
    vi_retrace_ticks: u32,
    controller_input_wait: Option<fn64_runtime::ControllerInputWait>,
}

/// The earliest instant device state changes by itself.
pub(crate) fn device_deadline() -> Option<u64> {
    let fabric = with_host(|host| host.device_fabric.next_deadline().map(|at| at.get()));
    // A paced phase resumed late runs at the next committed boundary.
    let rsp = crate::task_dispatch::rsp_wait_deadline().map(|at| at.max(sim_time()));
    fabric.into_iter().chain(rsp).min()
}

/// Install one requested clock target by visiting every combined hardware or
/// OS-timer deadline in chronological order. Each boundary reaches a
/// same-cycle fixpoint in the fixed device-before-timer order while guest
/// coroutines remain suspended.
/// The earliest pending event the central time commit walks: device fabric,
/// paced RSP resume, HostKernel completion, or OS timer.
fn next_central_deadline() -> Option<u64> {
    let device = device_deadline();
    let (timer, host_kernel) = with_executor(|exec| {
        (
            exec.next_timer_deadline(),
            exec.host_kernel_work_deadline()
                .map(fn64_runtime::EmulatedInstant::get),
        )
    });
    [device, host_kernel, timer].into_iter().flatten().min()
}

/// The last instant the running `thread` may spin an inert idle loop to in
/// one checkpoint: the first central deadline or Compare match, or `None`
/// when the next checkpoint could switch threads. See
/// [`fn64_runtime::Executor::idle_spin_horizon`].
pub(crate) fn idle_spin_horizon(thread: fn64_runtime::ThreadId) -> Option<u64> {
    let executor =
        with_executor(|exec| exec.idle_spin_horizon(thread, !crate::pi::issue_clock()))?.get();
    Some(with_device_deadline(executor))
}

/// The first instant anything outside the CPU changes by itself, or `None`
/// when that cannot be named. See [`fn64_runtime::Executor::event_horizon`].
#[cfg(feature = "recomp-rs")]
pub(crate) fn event_horizon() -> Option<u64> {
    let executor = with_executor(|exec| exec.event_horizon())?.get();
    Some(with_device_deadline(executor))
}

fn with_device_deadline(executor: u64) -> u64 {
    device_deadline().map_or(executor, |device| device.min(executor))
}

/// Passes one cycle may take before the event loop traps. A cycle's work is a
/// short chain (transfer, completion, next transfer); a chain this long feeds
/// itself without spending time.
const SAME_CYCLE_PASS_LIMIT: u32 = 4096;

fn commit_time_target(target: u64) -> Result<u32, GuestCrashReport> {
    commit_time_target_with_settle(target, settle_renderer_before_boundary)
}

fn commit_time_target_with_settle(
    target: u64,
    mut settle_renderer: impl FnMut(u64),
) -> Result<u32, GuestCrashReport> {
    let current = sim_time();
    assert!(
        target >= current,
        "central time target regressed from {current} to {target}"
    );
    let mut vi_retrace_ticks = 0u32;
    let mut same_cycle_passes = 0u32;
    loop {
        crate::guest_crash::ensure_running()?;
        let boundary = next_central_deadline()
            .filter(|deadline| *deadline <= target)
            .unwrap_or(target);
        assert!(
            boundary >= sim_time(),
            "central deadline {boundary} precedes executor time {}",
            sim_time()
        );

        // Exact interleaving closed here: when the pending authoritative SI
        // poll is the very first event of this boundary its input is admitted
        // before the renderer is settled and before any clock or device
        // reaches the deadline, so a missing bundle returns with clocks,
        // RDRAM, SI, ordinal and renderer untouched and a retry loop cannot
        // advance anything. A poll that has an earlier event in the same cycle
        // is gated at its own turn inside the device fabric instead, once the
        // earlier events have committed (its PIF image is fixed while SI is
        // busy; the ordering keeps those events ahead of the wait). A
        // guest shim cannot be suspended mid-call to wait, so reaching a
        // missing poll from guest context is a loud trap.
        if let Err(wait) = crate::si::admit_due_controller_poll(boundary) {
            hold_or_trap_on_missing_poll(wait, boundary, target);
            return Ok(vi_retrace_ticks);
        }
        // Exact interleaving closed here: when ANY device event (such as a PI
        // DMA block landing, SP DMA, or an authoritative SI poll) shares
        // `boundary` STRICTLY BEFORE an unjoined `DpcPublish` or `DpcRetire`
        // in the fabric's `(deadline, sequence)` queue, execute those earlier
        // events first. Otherwise renderer settlement would copy pixels before
        // earlier-queued DMAs at the same cycle (inverting last-writer order on
        // exact ties) or join ahead of a gated missing SI poll.
        if with_host(|host| {
            host.device_fabric
                .has_pending_event_before_unjoined_dpc_at(fn64_runtime::EmulatedInstant::new(
                    boundary,
                ))
        }) {
            with_executor(|exec| exec.advance_clock_to(boundary));
            let ticks = crate::pi::try_advance_device_time_before_dpc_retire(boundary)?;
            #[cfg(feature = "recomp-rs")]
            crate::recompiled::exception_forensics::note_vi_interrupts(ticks);
            vi_retrace_ticks = vi_retrace_ticks
                .checked_add(ticks)
                .expect("VI retrace count overflow during pre-DPC same-cycle advance");
            if let Some(wait) = crate::si::take_controller_gate_hold() {
                hold_or_trap_on_missing_poll(wait, boundary, target);
                return Ok(vi_retrace_ticks);
            }
        }
        settle_renderer(boundary);
        crate::guest_crash::ensure_running()?;
        let refreshed_boundary = next_central_deadline()
            .filter(|deadline| *deadline <= target)
            .unwrap_or(target);
        // Exact interleaving: settlement may schedule a device deadline
        // earlier than the selected boundary (a test-injected or future
        // settle that publishes DP at `now + 1`). Restarting here prevents the
        // executor from advancing straight past it and delivering that edge
        // at the wrong emulated cycle. A retirement-deadline join adds none:
        // its DP edge is the boundary itself.
        if refreshed_boundary < boundary {
            assert!(
                refreshed_boundary >= sim_time(),
                "renderer settlement inserted deadline {refreshed_boundary} before executor time {}",
                sim_time()
            );
            continue;
        }
        with_executor(|exec| exec.advance_clock_to(boundary));
        let ticks = crate::pi::try_advance_device_time(boundary)?;
        #[cfg(feature = "recomp-rs")]
        crate::recompiled::exception_forensics::note_vi_interrupts(ticks);
        vi_retrace_ticks = vi_retrace_ticks
            .checked_add(ticks)
            .expect("VI retrace count overflow during central time advance");
        if let Some(wait) = crate::si::take_controller_gate_hold() {
            hold_or_trap_on_missing_poll(wait, boundary, target);
            return Ok(vi_retrace_ticks);
        }
        crate::task_dispatch::try_advance_due_rsp_waits()?;
        crate::pi::commit_due_host_kernel_work();
        with_executor(fn64_runtime::Executor::commit_due_time_events);
        crate::guest_crash::ensure_running()?;

        if crate::pi::issue_clock() {
            // Exact interleaving: a stage above may insert work due in this
            // same cycle after the device queue ran (a PI completion starts the
            // next transfer, a resumed RSP phase completes). Leaving it for the
            // next request would let the host's stops choose its cycle.
            if let Some(due) = next_central_deadline().filter(|at| *at <= boundary) {
                same_cycle_passes += 1;
                assert!(
                    same_cycle_passes < SAME_CYCLE_PASS_LIMIT,
                    "cycle {boundary} never becomes quiet: deadline {due} is still due after \
                     {same_cycle_passes} passes"
                );
                continue;
            }
            same_cycle_passes = 0;
        }
        if boundary == target {
            crate::si::release_reached_controller_time_target(target);
            crate::save_moment_census::on_walk_finished();
            return Ok(vi_retrace_ticks);
        }
        let next = next_central_deadline().unwrap_or(target);
        assert!(
            next > boundary,
            "same-cycle event fixpoint retained deadline {next} at {boundary}"
        );
    }
}

fn hold_or_trap_on_missing_poll(
    wait: fn64_runtime::ControllerInputWait,
    boundary: u64,
    target: u64,
) {
    assert!(
        ACTIVE_YIELDER.with(|cell| cell.get()).is_none(),
        "{wait}: guest-initiated device-time advance to cycle {boundary} reached an \
         authoritative controller poll whose input has not arrived; the host must supply \
         input before the guest can run to this instant"
    );
    crate::si::hold_controller_input_wait(wait, target);
}

/// Join a raw-DPC batch exactly when its deterministic retirement deadline
/// is the boundary about to be committed; never earlier.
///
/// The fabric's `DpcRetire` event is itself a device deadline, so the
/// selected boundary is never later than it. At the deadline the join blocks
/// (`RdpDeadline`) and redeems the retirement, which the following device
/// advance then fires. At any earlier boundary -- notably a VI edge -- there
/// is no join and no wall-clock poll: the worker keeps the backend, RDRAM
/// still holds the previous completed frame, and the retrace presents that
/// field (see `present_render_backend`). Worker speed therefore never changes
/// which guest cycle observes the batch.
fn settle_renderer_before_boundary(boundary: u64) {
    crate::task_dispatch::publish_due_async_lle_render_runs(boundary);
    if crate::task_dispatch::async_retirement_deadline()
        .is_some_and(|deadline| deadline.get() <= boundary)
    {
        crate::task_dispatch::join_async_lle_render_task(crate::RenderBatchJoinCause::RdpDeadline);
    }
}

impl VirtualTimeAdvance {
    /// Number of VI retraces the device fabric committed during the advance.
    pub const fn vi_retrace_ticks(self) -> u32 {
        self.vi_retrace_ticks
    }

    /// Set when an installed authoritative controller source has not yet
    /// delivered the input for the next SI poll. Device time stopped before
    /// that poll's deadline; see [`crate::controller_input_wait`].
    pub const fn controller_input_wait(self) -> Option<fn64_runtime::ControllerInputWait> {
        self.controller_input_wait
    }
}

/// Host-side virtual-clock driver.
///
/// Also samples the VI retrace cadence probe (ROADMAP R5 probe 3): this is the
/// only place the host advances the guest's virtual clock, so it is the one
/// seam where wall-clock and fired-tick counts can be correlated. The returned
/// delta comes from committed device notifications rather than a host-side
/// interval prediction, so callers can distinguish an actual VI edge from an
/// earlier DMA/RCP deadline.
pub fn advance_virtual_time(now: u64) -> VirtualTimeAdvance {
    crate::guest_crash::panic_on_crash(try_advance_virtual_time(now))
}

/// [`advance_virtual_time`], refused once the session has crashed: device
/// time must not move past the instant the crash report names.
pub fn try_advance_virtual_time(now: u64) -> Result<VirtualTimeAdvance, GuestCrashReport> {
    crate::guest_crash::ensure_running()?;
    // A retry while the held poll's input is still missing is a pure query:
    // it must not step an HLE render chunk or settle anything, or renderer
    // state would depend on how often the host retried. It only records that
    // the host now wants time to reach `now`, never shortening an earlier
    // held target.
    if let Some(wait) = crate::si::recheck_held_controller_wait() {
        crate::si::hold_controller_input_wait(wait, now);
        return Ok(VirtualTimeAdvance {
            vi_retrace_ticks: 0,
            controller_input_wait: Some(wait),
        });
    }
    crate::save_moment_census::on_step_or_advance_begin();
    // On the issue clock a chunk is a central deadline, not a host step.
    let steps_hle = !crate::pi::issue_clock();
    if steps_hle && !crate::si::take_hle_stepped_before_wait() {
        crate::task_dispatch::try_advance_hle_render_task()?;
    }
    let vi_retrace_ticks = commit_time_target(now)?;
    if steps_hle && crate::si::controller_input_wait().is_some() {
        crate::si::mark_hle_stepped_before_wait();
    }
    if vi_retrace_ticks != 0 {
        // Per-field latency census, off unless `FN64_FRAME_CENSUS=1`. Armed
        // here rather than from a harness `main` because this is the one seam
        // both the headless and windowed lanes cross, and because
        // `examples/wm2000-block-boot/src/main.rs` is hashed into the
        // canonical program identity -- a diagnostic must not move that
        // digest. `install` is `Once`-guarded and returns immediately when the
        // gate is absent, which is every non-diagnostic run.
        // Belt-and-braces: `FN64_PROFILE` normally arms from a pre-main
        // constructor, which is the only point early enough to beat the
        // `thread_local!` gate cells. This call covers a linker configuration
        // that drops the init section. `arm` is `Once`-guarded and returns
        // immediately when the flag is absent.
        crate::profile::arm();
        crate::frame_census::install();
        crate::frame_census::observe_vi_fields(vi_retrace_ticks, now);
    }
    let wait = crate::si::controller_input_wait();
    crate::save_moment_census::on_external_park(
        crate::save_moment_census::ParkKind::AdvanceVirtualTime,
        now,
        wait.is_some(),
    );
    Ok(VirtualTimeAdvance {
        vi_retrace_ticks,
        controller_input_wait: wait,
    })
}

/// Complete a time target that a prior `run_one_step` held on a missing
/// authoritative controller poll, without running another guest step or
/// stepping an HLE render chunk.
///
/// A ready peer's `run_one_step` runs `commit_time_target(T)` straight through
/// the SI poll at `D <= T` to `T` and returns to the host. When a late peer's
/// `run_one_step` stops at `D` with `held_target = Some(T)`, calling this once
/// input arrives finishes the exact same `commit_time_target(T)` and leaves
/// both peers at identical `(T, held_target = None)` before the next guest step.
pub fn resume_held_controller_time_target() -> VirtualTimeAdvance {
    crate::guest_crash::panic_on_crash(try_resume_held_controller_time_target())
}

/// [`resume_held_controller_time_target`], refused once the session has
/// crashed.
pub fn try_resume_held_controller_time_target() -> Result<VirtualTimeAdvance, GuestCrashReport> {
    crate::guest_crash::ensure_running()?;
    if let Some(wait) = crate::si::recheck_held_controller_wait() {
        return Ok(VirtualTimeAdvance {
            vi_retrace_ticks: 0,
            controller_input_wait: Some(wait),
        });
    }
    let Some(held_target) = crate::si::held_controller_time_target() else {
        assert!(
            crate::si::controller_input_wait().is_none(),
            "controller input wait must own a held time target"
        );
        return Ok(VirtualTimeAdvance {
            vi_retrace_ticks: 0,
            controller_input_wait: None,
        });
    };
    crate::save_moment_census::on_step_or_advance_begin();
    let hle_stepped = crate::si::take_hle_stepped_before_wait();
    let vi_retrace_ticks = commit_time_target(held_target)?;
    if hle_stepped && crate::si::controller_input_wait().is_some() {
        crate::si::mark_hle_stepped_before_wait();
    }
    let wait = crate::si::controller_input_wait();
    crate::save_moment_census::on_external_park(
        crate::save_moment_census::ParkKind::ResumeHeldController,
        held_target,
        wait.is_some(),
    );
    Ok(VirtualTimeAdvance {
        vi_retrace_ticks,
        controller_input_wait: wait,
    })
}

/// Next pending hardware-device or OS-timer deadline, or an immediately
/// runnable HLE renderer continuation, if any.
/// Guest slices charge little or no virtual time in the C lane, so a DMA
/// issued mid-slice lands its deadline at `sim_time + latency` -- one cycle
/// past what the post-slice commit reaches. A pump that only advances in
/// field-sized steps therefore delivers EVERY completion a full field late,
/// which breaks real issue-then-poll-next-cycle guest code (observed:
/// NWXE's hand-rolled joybus pipeline). Idle loops should advance to this
/// deadline first when it falls before their next scheduled tick.
pub fn next_device_deadline() -> Option<u64> {
    if crate::task_dispatch::hle_render_needs_progress() {
        return Some(sim_time());
    }
    let device = device_deadline();
    let timer = with_executor(|exec| exec.next_timer_deadline());
    let host_kernel = with_executor(|exec| {
        exec.host_kernel_work_deadline()
            .map(fn64_runtime::EmulatedInstant::get)
    });
    [device, host_kernel, timer].into_iter().flatten().min()
}

/// When the pending HostKernel operation completes, if there is one.
/// [`run_one_step`] commits it before resuming a guest. A lockstep host commits
/// it separately so that a controller poll reached on the way is observed
/// before that guest step whether or not its input had to be awaited.
pub fn host_kernel_work_deadline() -> Option<u64> {
    with_executor(|exec| {
        exec.host_kernel_work_deadline()
            .map(fn64_runtime::EmulatedInstant::get)
    })
}

/// Register the one process-wide RDRAM allocation with every runtime owner.
///
/// # Safety
/// `rdram` must address `rdram_len` live bytes until every guest coroutine and
/// device request has stopped using the process allocation and teardown has
/// released its publication owner. A test returning before thread-local
/// teardown must keep the allocation alive through that teardown.
pub unsafe fn register_process_rdram(rdram: *mut u8, rdram_len: usize) {
    assert!(!rdram.is_null(), "process RDRAM pointer must be non-null");
    assert!(rdram_len > 0, "process RDRAM length must be nonzero");
    with_host(|host| {
        if !host.runtime_rdram.is_null() {
            assert!(
                host.runtime_rdram == rdram && host.runtime_rdram_len == rdram_len,
                "process RDRAM registration cannot replace the live allocation: registered pointer={:?} length={}, requested pointer={rdram:?} length={rdram_len}",
                host.runtime_rdram,
                host.runtime_rdram_len,
            );
        }
        #[cfg(feature = "recomp-rs")]
        host.rdram_owner.get_or_insert_with(|| {
            fn64_cpu_runtime::runtime::RdramOwner::register(rdram, rdram_len)
        });
        host.runtime_rdram = rdram;
        host.runtime_rdram_len = rdram_len;
        host.native_execution_destinations.clear();
    });
    with_executor(|exec| {
        unsafe { exec.set_rdram_base_with_len(rdram, rdram_len) };
        // The executor mirrors `OSMesgQueue` fields into guest RDRAM through a
        // raw pointer, which no view type attributes. A queue may live inside
        // a watched executable range -- WM2000 has one at 0x8009b0b0 -- so
        // without this the mirror reads as memory changing under the
        // recompiler and fails the next dispatch. `fn64-runtime` cannot call
        // the recompiler crate in production (the dependency is dev-only and
        // deliberately one-way), so the host installs the hook.
        //
        // The hook PUBLISHES rather than observes. The mirror runs while a
        // host transaction is already open, and that transaction's ordering
        // boundary requires zero uncommitted child writer events -- so a
        // notification issued after a raw write is not enough. Routing through
        // `write_guest_physical` brackets the bytes in a child writer
        // transaction that commits before returning, which is the same path
        // every other attributed host write already takes.
        #[cfg(feature = "recomp-rs")]
        exec.set_queue_mirror_publisher(
            crate::recompiled::write_guest_physical_from_executor_queue_mirror,
        );
    });
    // SAFETY: this function's contract keeps the allocation live for the
    // session, and teardown disarms the reader before dropping an owned one.
    #[cfg(feature = "recomp-rs")]
    unsafe {
        crate::recompiled::exception_forensics::arm_from_env(rdram, rdram_len);
    }
}

/// Move the validated bootstrap allocation into `HostState` and register it.
///
/// This is where "RDRAM ownership moves into the runtime" becomes true: after
/// this returns, the only owner is `HostState`, the pointer is stable for the
/// process, and nothing outside can retain a `Vec` or a mutable borrow.
///
/// The allocation arrives as a [`crate::write_barrier::ProcessRdram`], which is
/// page-aligned when the bootstrap could `mmap` one. Page alignment is what the
/// `mprotect` write barrier requires and is otherwise invisible: the type
/// derefs to `[u8]` exactly as the `Box<[u8]>` it replaced did, and the
/// ownership contract is unchanged in every other respect.
#[cfg(feature = "recomp-rs")]
pub(crate) fn install_owned_process_rdram(
    mut storage: crate::write_barrier::ProcessRdram,
) -> (*mut u8, usize) {
    assert!(
        !storage.is_empty(),
        "owned process RDRAM allocation must be nonempty"
    );
    let pointer = storage.as_mut_ptr();
    let length = storage.len();
    with_host(|host| {
        assert!(
            host.owned_runtime_rdram.is_none() && host.runtime_rdram.is_null(),
            "owned process RDRAM cannot replace an existing allocation"
        );
        host.owned_runtime_rdram = Some(storage);
    });
    // SAFETY: HostState now owns the allocation for the runtime lifetime.
    unsafe { register_process_rdram(pointer, length) };
    (pointer, length)
}

/// The registered process RDRAM allocation, as `(base, len)`.
///
/// A null base means none is registered. The write barrier needs the base to
/// compute page addresses; nothing else should reach for this.
#[cfg(feature = "recomp-rs")]
pub(crate) fn registered_process_rdram() -> (*mut u8, usize) {
    with_host(|host| (host.runtime_rdram, host.runtime_rdram_len))
}

#[cfg(feature = "dynamic-mapped-runtime")]
thread_local! {
    /// Fast thread-local gate so dynamic block turns skip borrowing the TLS `HOST`
    /// `RefCell` when no TLB-mapped running-thread global is waiting to be installed.
    static MAPPED_RUNNING_THREAD_GLOBAL_PENDING: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

#[cfg(feature = "dynamic-mapped-runtime")]
#[inline]
pub(crate) fn note_mapped_running_thread_global_pending(pending: bool) {
    MAPPED_RUNNING_THREAD_GLOBAL_PENDING.with(|flag| flag.set(pending));
}

#[cfg(all(feature = "dynamic-mapped-runtime", any(test, not(feature = "turn-check"))))]
#[inline]
pub(crate) fn mapped_running_thread_global_pending() -> bool {
    MAPPED_RUNNING_THREAD_GLOBAL_PENDING.with(std::cell::Cell::get)
}

/// Install the structurally discovered guest global that libultra's exception
/// handler reads to find the current `OSThread`.
pub fn set_guest_running_thread_global(vram: u32) {
    if !(0x8000_0000..0xc000_0000).contains(&vram) {
        // TLB-mapped: no physical address until the guest maps it.
        with_host(|host| {
            assert!(
                host.guest_running_thread_global_mapped.is_none_or(|known| known == vram),
                "guest running-thread global cannot change after installation"
            );
            host.guest_running_thread_global_mapped = Some(vram);
            #[cfg(feature = "dynamic-mapped-runtime")]
            if host.guest_running_thread_global.is_none() {
                note_mapped_running_thread_global_pending(true);
            }
        });
        return;
    }
    let address = RdramAddr::from_gpr(u64::from(vram));
    with_host(|host| {
        assert!(
            host.guest_running_thread_global.is_none()
                || host.guest_running_thread_global == Some(address),
            "guest running-thread global cannot change after installation"
        );
        host.guest_running_thread_global = Some(address);
        #[cfg(feature = "dynamic-mapped-runtime")]
        note_mapped_running_thread_global_pending(false);
    });
}

/// Move the running-thread mirror to the global of a libultra copy installed
/// after boot. Only that copy's code still runs; the previous global may now
/// be ordinary data, so it is left alone.
#[cfg(feature = "dynamic-mapped-runtime")]
pub(crate) fn retarget_guest_running_thread_global(address: RdramAddr) {
    with_host(|host| host.guest_running_thread_global = Some(address));
    note_mapped_running_thread_global_pending(false);
}

/// Take a TLB-mapped running-thread global that has not been installed yet,
/// if `translate` now maps it to RDRAM; it becomes the installed global.
#[cfg(feature = "dynamic-mapped-runtime")]
#[inline]
pub(crate) fn install_mapped_running_thread_global(
    translate: impl FnOnce(u32) -> Option<u32>,
) -> Option<(u32, u32)> {
    if !MAPPED_RUNNING_THREAD_GLOBAL_PENDING.with(std::cell::Cell::get) {
        return None;
    }
    let vaddr = with_host(|host| {
        let pending = host
            .guest_running_thread_global_mapped
            .filter(|_| host.guest_running_thread_global.is_none());
        if pending.is_none() {
            note_mapped_running_thread_global_pending(false);
        }
        pending
    })?;
    let physical = translate(vaddr)?;
    with_host(|host| {
        host.guest_running_thread_global_mapped = None;
        host.guest_running_thread_global = Some(RdramAddr::from_offset(physical));
    });
    note_mapped_running_thread_global_pending(false);
    Some((vaddr, physical))
}

/// The running-thread global and the running coroutine's guest `OSThread`
/// handle, when both are known: what a thread switch would mirror now.
#[cfg(feature = "dynamic-mapped-runtime")]
pub(crate) fn active_running_thread_mirror() -> Option<(RdramAddr, u32)> {
    let thread_id = crate::ACTIVE_THREAD_ID.with(std::cell::Cell::get)?;
    with_host(|host| {
        let global = host.guest_running_thread_global?;
        let handle = host.thread_handle_vrams.get(&thread_id).copied()?;
        Some((global, handle))
    })
}

fn mirror_guest_running_thread(thread_id: ThreadId) -> bool {
    let configured = with_host(|host| {
        let global = host.guest_running_thread_global?;
        let handle = host.thread_handle_vrams.get(&thread_id).copied()?;
        Some((global, handle, host.runtime_rdram, host.runtime_rdram_len))
    });
    let Some((global, handle, rdram, rdram_len)) = configured else {
        // The synthetic bootstrap coroutine has no guest OSThread object.
        return false;
    };
    assert!(
        !rdram.is_null(),
        "guest running-thread mirror has no process RDRAM"
    );
    assert!(
        global.offset() as usize + 4 <= rdram_len,
        "guest running-thread global {:#010x} exceeds registered RDRAM length {rdram_len:#x}",
        global.offset()
    );
    #[cfg(feature = "recomp-rs")]
    if crate::recompiled::commit_scheduler_running_thread_mirror(
        crate::recompiled::SchedulerRunningThreadMirrorV1::new(thread_id, global, handle),
    ) {
        return true;
    }
    let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram) };
    unsafe { storage.write_u32(global, handle) };
    false
}

/// Copy the complete physical RDRAM device in logical guest-byte order.
///
/// The registered allocation can include fn64's host-only sparse MMIO window;
/// release evidence must cover exactly the first eight MiB visible to the N64.
/// `None` means no process RDRAM has been registered. A partial registration is
/// an invalid runtime configuration and traps by name rather than producing a
/// partial observation.
///
/// The process runtime is single-threaded. Callers must invoke this only at a
/// host boundary where no guest coroutine or device operation is executing;
/// the boot harness's committed-VI token is the production owner of that
/// boundary.
pub fn copy_registered_physical_rdram_logical() -> Option<Vec<u8>> {
    let (rdram, allocation_len) = with_host(|host| (host.runtime_rdram, host.runtime_rdram_len));
    if rdram.is_null() {
        assert_eq!(
            allocation_len, 0,
            "registered process RDRAM has a length but no storage pointer"
        );
        return None;
    }
    assert!(
        allocation_len >= fn64_runtime::rdram::DEFAULT_RDRAM_SIZE,
        "registered process RDRAM length {allocation_len:#x} does not cover the required {:#x}-byte physical device",
        fn64_runtime::rdram::DEFAULT_RDRAM_SIZE
    );

    // SAFETY: registration owns a process-lifetime allocation, the length
    // check above covers the complete physical device, and the host-boundary
    // contract excludes concurrent guest/device access for this call.
    Some(unsafe {
        fn64_runtime::rdram::with_physical_rdram_read(rdram, allocation_len, |physical| {
            let mut logical = vec![0; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
            for (offset, byte) in logical.iter_mut().enumerate() {
                *byte = physical.read_u8(RdramAddr::from_offset(
                    u32::try_from(offset).expect("physical RDRAM offset exceeds u32"),
                ));
            }
            logical
        })
    })
}

/// Read the registered physical RDRAM device through a call-scoped capability.
///
/// [`copy_registered_physical_rdram_logical`] answers "what does the whole
/// device contain" for one-shot release evidence; it allocates eight MiB and
/// reads it a byte at a time. A windowed host presenting the VI framebuffer
/// asks a different question sixty times a second -- "what is in these ~150 KiB
/// right now" -- and cannot pay that price per frame. This exposes the same
/// capability the internal presentation path already uses
/// (`task_dispatch::present_render_backend`) so an out-of-process presenter can
/// read exactly the span it needs without copying the device or manufacturing a
/// competing Rust slice.
///
/// `None` means no process RDRAM has been registered, which is the honest
/// answer before boot rather than an empty read.
///
/// The process runtime is single-threaded. Callers must invoke this only at a
/// host boundary where no guest coroutine or device operation is executing --
/// the same contract [`copy_registered_physical_rdram_logical`] documents. A
/// windowed presenter satisfies it by reading between executor pumps.
pub fn with_registered_physical_rdram_read<R>(
    read: impl for<'call> FnOnce(fn64_runtime::PhysicalRdramRead<'call>) -> R,
) -> Option<R> {
    let (rdram, allocation_len) = with_host(|host| (host.runtime_rdram, host.runtime_rdram_len));
    if rdram.is_null() {
        assert_eq!(
            allocation_len, 0,
            "registered process RDRAM has a length but no storage pointer"
        );
        return None;
    }
    // SAFETY: registration owns a process-lifetime allocation, and the
    // host-boundary contract above excludes concurrent guest/device access for
    // this call. The higher-ranked capability prevents the reader from
    // retaining it past the call, so no competing borrow can outlive us.
    Some(unsafe { fn64_runtime::with_physical_rdram_read(rdram, allocation_len, read) })
}

/// Write logical guest bytes into the registered physical RDRAM image at a
/// host boundary where no guest coroutine or device operation is running.
#[doc(hidden)]
pub fn write_registered_physical_rdram_logical(offset: u32, bytes: &[u8]) -> bool {
    let (rdram, allocation_len) = with_host(|host| (host.runtime_rdram, host.runtime_rdram_len));
    if rdram.is_null() {
        assert_eq!(
            allocation_len, 0,
            "registered process RDRAM has a length but no storage pointer"
        );
        return false;
    }
    let end = (offset as usize)
        .checked_add(bytes.len())
        .expect("physical RDRAM write end overflow");
    assert!(
        end <= allocation_len.min(fn64_runtime::rdram::DEFAULT_RDRAM_SIZE),
        "physical RDRAM write [{offset:#x}, {end:#x}) exceeds installed RAM"
    );
    // SAFETY: registration owns a process-lifetime allocation of `allocation_len`
    // bytes, `end <= allocation_len` was checked above, and the host-boundary
    // contract guarantees no guest coroutine or device operation accesses RDRAM
    // concurrently.
    let slice = unsafe { std::slice::from_raw_parts_mut(rdram, allocation_len) };
    fn64_runtime::RdramViewMut::from_storage(slice)
        .write_logical_bytes(fn64_runtime::RdramAddr::from_offset(offset), bytes);
    true
}

/// Create and start thread 0 running `recomp_entrypoint` -- the harness's
/// boot entry point. `recomp_entrypoint`'s own body (verified directly
/// against `RecompiledFuncs/funcs_0.c`) computes its own jump target from
/// literal immediates with no dependency on incoming register state, so an
/// all-zero `RecompContext` is the correct, real starting state (matching
/// what a fresh `OSThread`'s initial register file honestly is before any
/// game code has run), not a placeholder.
///
/// # Safety
/// `rdram` must be a valid pointer to the process's one shared `rdram_len`-byte
/// buffer, live for at least as long as any coroutine spawned here might run
/// (the whole process, per `docs/DESIGN.md` section 3). `entry` must be
/// `recomp_entrypoint` (or a real `recomp_func_t`-shaped function with the
/// same contract) -- the boot harness passes the real generated symbol.
pub unsafe fn boot_thread0(
    rdram: *mut u8,
    rdram_len: usize,
    entry: RecompFunc,
    thread_id: ThreadId,
    priority: Priority,
) {
    unsafe { register_process_rdram(rdram, rdram_len) };
    let rdram_addr = rdram as usize;
    let initial_rcp_interrupt_mask = live_saved_rcp_interrupt_mask();
    with_executor(|exec| {
        exec.create_thread_with_saved_rcp_interrupt_mask(
            thread_id,
            priority,
            initial_rcp_interrupt_mask,
            move |yielder, first_input| {
                let rdram_ptr = rdram_addr as *mut u8;
                with_active_yielder(thread_id, rdram_ptr, yielder, || {
                    let _ = first_input;
                    let mut ctx = RecompContext::zeroed();
                    ctx.arm_fpr_alias();
                    let ctx_ptr = &mut ctx as *mut RecompContext;
                    with_legacy_recomp_context(&mut ctx, || unsafe { entry(rdram_ptr, ctx_ptr) });
                });
            },
        );
        exec.start_thread(thread_id);
    });
}

/// Run one scheduling step (see `Executor::run_one_step`'s doc comment).
/// Returns `false` when nothing was runnable -- the harness should then
/// call `advance_virtual_time` to make host-driven progress (VI retrace,
/// due timers) before trying again.
///
/// This is THE seam that re-arms the coroutine-context thread-locals (see
/// `THREAD_CONTEXTS`' doc comment) to the thread ABOUT to be resumed --
/// every caller in this crate (including this crate's own tests) must
/// dispatch a scheduling step through this function (or `run_to_idle`,
/// below), never a bare `exec.run_one_step()`/`exec.run_to_idle()` inside a
/// `with_executor` closure, or the re-arm is skipped and the bug this wave
/// fixed reappears.
///
/// Panics with the crash report once an ABI entry point has crashed the
/// session; hosts that surface the report themselves call
/// [`try_run_one_step`].
pub fn run_one_step() -> bool {
    crate::guest_crash::panic_on_crash(try_run_one_step())
}

/// [`run_one_step`], returning the session's [`GuestCrashReport`] instead of
/// stepping once an ABI entry point has crashed it -- including the step whose
/// resumed thread crashed, before any device time is committed past the crash.
pub fn try_run_one_step() -> Result<bool, GuestCrashReport> {
    crate::guest_crash::ensure_running()?;
    // Mark the dynamic extent of this function so `present_render_backend` can
    // record which side of the executor seam each VI presentation ran on. See
    // `INSIDE_RUN_ONE_STEP`: this exists to make a reachability claim
    // falsifiable rather than argued, because `telemetry.rs` currently
    // subtracts `vi_present_ns` out of `executor_ns` and the call graph says
    // presentation is reached from the harness, outside it.
    //
    // A guard type rather than a set/clear pair: the body below can panic
    // (`recompiled_gap_panic` on any dispatch fault), and a leaked `true` would
    // silently misattribute every later presentation to the executor -- turning
    // a diagnostic into a source of the exact error it exists to detect.
    struct StepDepth;
    impl Drop for StepDepth {
        fn drop(&mut self) {
            crate::task_dispatch::INSIDE_RUN_ONE_STEP.with(|f| f.set(false));
        }
    }
    crate::task_dispatch::INSIDE_RUN_ONE_STEP.with(|f| f.set(true));
    let _step_depth = StepDepth;
    crate::save_moment_census::on_step_or_advance_begin();
    let started = crate::task_dispatch::time_pump_stages().then(std::time::Instant::now);
    if let Some(held_target) = crate::si::held_controller_time_target() {
        // A previous step's committed time target stopped at a controller poll
        // whose input had not arrived. No guest may run until that target is
        // reached, or it would observe an instant a replay never exposes.
        commit_time_target(held_target)?;
        if crate::si::controller_input_wait().is_some() {
            return Ok(false);
        }
    }
    if let Some(deadline) = with_executor(|exec| {
        exec.host_kernel_work_deadline()
            .map(fn64_runtime::EmulatedInstant::get)
    }) {
        // Exact interleaving closed here: interrupt acceptance parks the
        // interrupted thread while leaving it runnable -> the outer host asks
        // for another scheduling step -> central time reaches and commits the
        // exact HostKernel work before any thread can receive a new RunToken.
        commit_time_target(deadline)?;
        if crate::si::controller_input_wait().is_some() {
            return Ok(false);
        }
    }
    // Split `executor_ns`, which has no sub-counters and is 61% of a WM2000
    // render field. Separately gated from `PHASE_TIMING` because these clocks
    // are inside the hottest loop here; see `EXECUTOR_SPLIT`'s doc comment.
    let split = executor_split_enabled();
    let resume_started = split.then(std::time::Instant::now);
    let (stepped, now, crash) = with_executor(|exec| {
        // `peek_next_thread` is a read-only preview of exactly which thread
        // `exec.run_one_step()` is about to resume -- read it BEFORE the
        // resume so the correct thread's context is active for the entire
        // duration of that resume (including every `_recomp` shim call the
        // thread's body makes after waking, up to and including its next
        // suspend). `None` means nothing is runnable -- no resume will
        // happen, so no context needs arming.
        let stepped = match exec.peek_next_thread() {
            Some(id) => {
                // Close scheduler selection -> exception-handler observation:
                // the selected coroutine's guest OSThread pointer is visible
                // before its first instruction and cannot interleave with a
                // different resume because `run_one_step` owns RunToken.
                // Timed apart from the resume below: under `recomp-rs` this
                // is a FULL watched-region journal reconcile (see
                // `EXEC_MIRROR_NS`), not the four-byte store its name
                // suggests, and it runs on every step.
                let mirrored_clean = match split.then(std::time::Instant::now) {
                    Some(at) => {
                        let clean = mirror_guest_running_thread(id);
                        note_executor_split(
                            &EXEC_MIRROR_NS,
                            Some(&EXEC_MIRROR_CALLS),
                            at.elapsed().as_nanos() as u64,
                        );
                        clean
                    }
                    None => mirror_guest_running_thread(id),
                };
                #[cfg(feature = "recomp-rs")]
                let _step_clean_guard =
                    crate::recompiled::clean_handoff::arm_for_step(mirrored_clean);
                #[cfg(not(feature = "recomp-rs"))]
                let _ = mirrored_clean;
                with_rearmed_context(id, || {
                    exec.run_one_step_with_thread_switch(|switch| {
                        // Exact interleaving closed here: A suspends, the
                        // scheduler selects B, B's saved MI mask is latched,
                        // then B executes its first instruction. RunToken
                        // prevents any other coroutine from interposing.
                        crate::pi::latch_mi_interrupt_mask(u32::from(
                            switch.saved_rcp_interrupt_mask.bits(),
                        ));
                        #[cfg(feature = "recomp-rs")]
                        fn64_cpu_runtime::cpi::flush_predecessor();
                        #[cfg(feature = "recomp-rs")]
                        crate::recompiled::exception_forensics::note_host_thread_switch(
                            switch.from,
                            switch.to,
                        );
                    })
                })
            }
            None => exec.run_one_step(),
        };
        let target = exec
            .take_pending_time_target()
            .map(fn64_runtime::EmulatedInstant::get)
            .unwrap_or_else(|| exec.sim_time());
        (stepped, target, exec.guest_crash())
    });
    match crash {
        fn64_runtime::GuestCrashState::Running => {}
        fn64_runtime::GuestCrashState::Crashed { thread } => {
            return Err(crate::guest_crash::session_crash().unwrap_or_else(|| {
                panic!("guest thread {thread} parked as crashed without a crash report")
            }));
        }
        fn64_runtime::GuestCrashState::HostFault => {
            return Err(crate::guest_crash::session_crash().unwrap_or_else(|| {
                panic!("host device fault stopped the session without a crash report")
            }));
        }
    }
    // Closes over the whole `with_executor` body -- scheduler pick, the
    // mirror boundary, and the coroutine resume. `exec_mirror_ns` is nested
    // inside this, not a peer of it; the census subtracts.
    if let Some(at) = resume_started {
        note_executor_split(&EXEC_RESUME_NS, None, at.elapsed().as_nanos() as u64);
    }
    if stepped {
        // `run_one_step` returns only after a yielding coroutine is fully
        // suspended. Commit the ABI-owned device fabric at that exact guest
        // time before any later scheduling step can resume a guest. This
        // closes the interleaving checkpoint-yield -> same-thread resume ->
        // overdue PI completion, which would otherwise execute one extra
        // translated block before bytes/MI/queue state became observable.
        match split.then(std::time::Instant::now) {
            Some(at) => {
                commit_time_target(now)?;
                note_executor_split(&EXEC_DEVTIME_NS, None, at.elapsed().as_nanos() as u64);
            }
            None => {
                commit_time_target(now)?;
            }
        }
    }
    if let Some(started) = started {
        EXECUTOR_NS.with(|total| {
            total.set(
                total
                    .get()
                    .saturating_add(started.elapsed().as_nanos() as u64),
            );
        });
        EXECUTOR_CALLS.with(|calls| calls.set(calls.get() + 1));
    }
    dump_rdram_at_step(stepped);
    heartbeat(stepped, now);
    crate::save_moment_census::on_external_park(
        crate::save_moment_census::ParkKind::RunOneStep { stepped },
        now,
        crate::si::controller_input_wait().is_some(),
    );
    Ok(stepped)
}

struct RdramDumpAtStep {
    step: u64,
    directory: std::path::PathBuf,
}

fn rdram_dump_at_step() -> Option<&'static RdramDumpAtStep> {
    static CONFIG: std::sync::OnceLock<Option<RdramDumpAtStep>> = std::sync::OnceLock::new();
    CONFIG
        .get_or_init(|| {
            crate::diag_env::diag_env("FN64_RDRAM_DUMP_AT_STEP")
                .map(|value| RdramDumpAtStep {
                    step: value
                        .parse::<u64>()
                        .expect("FN64_RDRAM_DUMP_AT_STEP must be an unsigned integer"),
                    directory: crate::diag_env::diag_env("FN64_RDRAM_DUMP_DIR")
                        .map(std::path::PathBuf::from)
                        .expect("FN64_RDRAM_DUMP_DIR must be set with FN64_RDRAM_DUMP_AT_STEP"),
                })
        })
        .as_ref()
}

thread_local! {
    static RDRAM_DUMP_STEPS: Cell<u64> = const { Cell::new(0) };
    static RDRAM_DUMP_DONE: Cell<bool> = const { Cell::new(false) };
    static HEARTBEAT_STEPS: Cell<u64> = const { Cell::new(0) };
    static HEARTBEAT_IDLE_STEPS: Cell<u64> = const { Cell::new(0) };
}

fn reset_step_probes_for_session() {
    RDRAM_DUMP_STEPS.with(|steps| steps.set(0));
    RDRAM_DUMP_DONE.with(|dumped| dumped.set(false));
    HEARTBEAT_STEPS.with(|steps| steps.set(0));
    HEARTBEAT_IDLE_STEPS.with(|idle| idle.set(0));
    crate::save_moment_census::reset_for_session();
}

fn dump_rdram_at_step(stepped: bool) {
    let Some(config) = rdram_dump_at_step() else {
        return;
    };
    if !stepped || RDRAM_DUMP_DONE.with(Cell::get) {
        return;
    }
    let step = RDRAM_DUMP_STEPS.with(|steps| {
        let next = steps.get() + 1;
        steps.set(next);
        next
    });
    if step != config.step {
        return;
    }

    let (rdram, allocation_len) = with_host(|host| (host.runtime_rdram, host.runtime_rdram_len));
    let physical_len = fn64_runtime::rdram::DEFAULT_RDRAM_SIZE;
    assert!(
        !rdram.is_null() && allocation_len >= physical_len,
        "FN64_RDRAM_DUMP_AT_STEP requires a registered {physical_len:#x}-byte RDRAM image"
    );
    std::fs::create_dir_all(&config.directory)
        .unwrap_or_else(|error| panic!("FN64_RDRAM_DUMP_DIR {:?}: {error}", config.directory));
    let path = config.directory.join(format!("rdram-step-{step}.bin"));
    // SAFETY: process registration owns these bytes for the runtime lifetime,
    // and run_one_step has returned to the host boundary before this read.
    // The guard is built over the whole registered allocation, so the
    // narrower physical window below is bounds-checked against it rather
    // than asserted by hand.
    let rdram_guard = unsafe { crate::rdram_view::ProcessRdram::new(rdram, allocation_len) };
    std::fs::write(&path, rdram_guard.storage_range(0, physical_len))
        .unwrap_or_else(|error| panic!("writing RDRAM dump {path:?}: {error}"));
    RDRAM_DUMP_DONE.with(|dumped| dumped.set(true));
    eprintln!(
        "[fn64-abi] dumped RDRAM image ({physical_len:#x} bytes) at step {step} to {}",
        path.display()
    );
}

/// Steps between `FN64_HEARTBEAT` reports, or 0 when the gate is off.
///
/// Diagnostics only: a scheduling step is silent unless the harness happens to
/// log at it, and WM2000's route schedule stops producing input EDGES at
/// controller read 600 -- so a run that is progressing perfectly well and a run
/// that is wedged look identical on stdout. This gate distinguishes them by
/// printing virtual time and step count on a fixed step cadence regardless of
/// what the guest is doing.
///
/// `FN64_HEARTBEAT=<steps>`; absent, empty, `0`, or unparseable means off, on
/// the same reasoning as `write_barrier::env_flag` (an A/B whose off lane is
/// silently the on lane is worse than no A/B).
fn heartbeat_interval() -> u64 {
    static INTERVAL: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *INTERVAL.get_or_init(|| {
        crate::diag_env::diag_env("FN64_HEARTBEAT")
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .unwrap_or(0)
    })
}

fn heartbeat(stepped: bool, now: u64) {
    let interval = heartbeat_interval();
    if interval == 0 {
        return;
    }
    if !stepped {
        HEARTBEAT_IDLE_STEPS.with(|idle| idle.set(idle.get() + 1));
    }
    let count = HEARTBEAT_STEPS.with(|steps| {
        let next = steps.get() + 1;
        steps.set(next);
        next
    });
    if count % interval != 0 {
        return;
    }
    let (graphics_tasks, audio_tasks) = task_counts();
    // The controller READ ORDINAL is the route schedule's clock, and the
    // schedule's own annotation calls the long no-input tail "the cheapest
    // discriminator". Reporting it here is what makes that discriminator
    // readable: the harness only logs on an input EDGE, and the schedule has
    // no edge after read 600, so the ordinal is otherwise invisible exactly
    // where it matters most.
    let port0_reads = with_host(|host| {
        host.controller_operations
            .iter()
            .filter(|operation| {
                operation.port == 0
                    && operation.device
                        == fn64_runtime::ControllerOperationDevice::StandardController
                    && operation.operation == fn64_runtime::ControllerOperationKind::Read
            })
            .count()
    });
    eprintln!(
        "[fn64-heartbeat] steps={count} sim_time={now} idle_steps={} gfx_submits={graphics_tasks} audio_submits={audio_tasks} port0_reads={port0_reads}",
        HEARTBEAT_IDLE_STEPS.with(Cell::get),
    );
}

/// Priority the next [`run_one_step`] will dispatch, or `None` when the run
/// queue is empty. The window driver uses `OS_PRIORITY_IDLE` as the explicit
/// quiescence boundary documented by libultra rather than guessing from a
/// wall-time or step-count threshold.
pub fn next_runnable_priority() -> Option<Priority> {
    with_executor(|exec| exec.peek_next_priority())
}

/// Whether any guest `OSThread` at or above `OS_PRIORITY_IDLE` has been
/// started on the live executor. Paired with [`next_runnable_priority`] so
/// host drains let pre-scheduler `boot()` run to completion while quiescing a
/// post-`osStartThread` bootstrap spin loop once higher-priority threads block.
pub fn has_started_guest_thread() -> bool {
    with_executor(|exec| exec.has_started_guest_thread())
}

/// Run until the run queue is idle (every thread finished or blocked). See
/// `run_one_step`'s doc comment -- this loops it rather than calling
/// `Executor::run_to_idle` directly, so every individual resume inside the
/// loop gets its own correctly-armed context (a single re-arm before the
/// whole loop would be exactly as wrong as the original bug once a second
/// thread's turn came up).
pub fn run_to_idle() {
    crate::guest_crash::panic_on_crash(try_run_to_idle());
}

/// [`run_to_idle`], stopping with the crash report if a step crashes.
pub fn try_run_to_idle() -> Result<(), GuestCrashReport> {
    while try_run_one_step()? {}
    Ok(())
}

/// Seal the process-wide runtime for normal host-process teardown.
///
/// Recompiled threads commonly finish a bounded run suspended inside an
/// `extern "C"` blocking shim. Rust TLS destruction would otherwise make
/// `corosensei` force-unwind those native stacks across a non-unwind FFI
/// boundary, which aborts after an otherwise successful run. This terminal
/// operation detaches only started, unfinished guest coroutines, clears every
/// saved pointer into those stacks, and makes all later executor access trap.
/// The operating system reclaims the detached stack allocations when the
/// process exits.
///
/// This must be called only from the host between scheduling steps, after all
/// evidence and guest-visible persistence work is complete. It is not guest
/// `osDestroyThread` behavior and must never be used to reset or continue a
/// runtime in the same process.
pub fn prepare_process_exit() -> fn64_runtime::ProcessExitSummary {
    #[cfg(feature = "recomp-rs")]
    crate::recompiled::exception_forensics::note_run_ended();
    // Take the barrier down before anything else. Teardown writes RDRAM from
    // several paths and then drops the allocation; a page left `PROT_READ`
    // would fault somewhere in that sequence, and after the drop the handler's
    // recorded region would name memory the allocator has reclaimed.
    //
    // `force_disarm` rather than `disarm_and_capture`: the latter answers "what
    // faulted" and, on a boundary where nothing did, deliberately leaves the
    // region protected rather than paying two syscalls to restore the state it
    // is already in. That is right for a boundary and wrong for teardown, which
    // needs the region genuinely writable, not merely observed.
    #[cfg(feature = "recomp-rs")]
    {
        crate::recompiled::clean_handoff::clear_all();
        crate::write_barrier::guard::teardown();
    }
    // Task 6.2 Step 1: the join census's one summary line, emitted before
    // teardown drops the state it counted. A no-op unless armed.
    crate::task_dispatch::render_join_census::report_render_join_census();
    crate::task_dispatch::drop_backends();
    crate::task_dispatch::rdp_cost_shadow::end_session();
    let summary = EXECUTOR.with(|slot| {
        slot.with(|slot| {
            let ExecutorSlot::Active(executor) = slot else {
                panic!("fn64 prepare_process_exit called more than once");
            };
            let summary = executor.prepare_process_exit();
            *slot = ExecutorSlot::PreparedForProcessExit;
            summary
        })
    });
    with_host(|host| {
        host.runtime_rdram = std::ptr::null_mut();
        host.runtime_rdram_len = 0;
        #[cfg(feature = "recomp-rs")]
        {
            host.rdram_owner = None;
            host.owned_runtime_rdram = None;
        }
    });
    THREAD_CONTEXTS.with(|contexts| contexts.borrow_mut().clear());
    ACTIVE_YIELDER.with(|active| active.set(None));
    ACTIVE_THREAD_ID.with(|active| active.set(None));
    ACTIVE_RDRAM.with(|active| active.set(std::ptr::null_mut()));
    ACTIVE_LEGACY_RECOMP_CONTEXT.with(|active| active.set(None));
    summary
}

/// Tear down the active in-process emulation session on the calling thread and
/// reset every session-scoped `fn64-abi` and `fn64-runtime` owner to a clean
/// initial state so the same OS process (and even the same OS thread) can
/// immediately boot another title with zero leaked OS threads, coroutine
/// stacks, audio streams, or session-scoped TLS state.
///
/// Unlike [`prepare_process_exit`] (which permanently seals the thread's
/// executor and forgets suspended coroutine stacks until process exit), this
/// reclaims every suspended coroutine's 8 MiB `corosensei` stack without
/// unwinding across non-unwind `extern "C"` frames, joins and shuts down the
/// persistent `fn64-rdp` worker thread and any registered audio stream, and
/// restores a brand-new `Executor` and `HostState`.
///
/// Must be called only from the host between scheduling steps (never from
/// inside an active guest coroutine, and never after [`prepare_process_exit`]
/// sealed the thread). Callers that need cartridge saves or pending FlashRAM
/// writes flushed to disk should call [`crate::settle_flash_at_current_time`]
/// and [`crate::flush_save`] immediately before this call.
///
/// # Known nonclaims
///
/// - `corosensei::Coroutine::force_reset` reclaims suspended native stacks
///   without running stack-frame destructors. In the C lane (`boot_thread0` /
///   `osCreateThread_recomp`), coroutine closures capture only `Copy` state, so
///   zero heap memory is retained. In the `recomp-rs` block/catalog lanes,
///   suspended coroutine frames own `Rc`-backed live-program handles
///   (`CanonicalLiveBlockProgramV1`, `BlockProgram`, `BootContext`), so
///   tearing down a suspended `recomp-rs` coroutine retains those heap
///   allocations until a follow-up shifts those frames to borrow from TLS per
///   step.
/// - Process-wide `atexit` diagnostic counters (`render_join_census`,
///   `dpc_copy_census`, `session_phase_census`, `mprotect_census`),
///   `write_barrier::POISONED` (latched fail-closed if a fault ever
///   poisoned the process-wide signal handler), optional `fn64_cpu_runtime`
///   `diagnostic-targeted-checkpoint` TLS, and
///   `fn64_cpu_runtime::rom_image::NORMALIZED_ROM_IMAGE` remain process-scoped.
pub fn teardown_and_reset_session() -> fn64_runtime::SessionTeardownSummary {
    assert!(
        ACTIVE_YIELDER.with(|active| active.get().is_none()),
        "fn64 teardown_and_reset_session cannot run from inside an active guest coroutine"
    );
    EXECUTOR.with(|slot| {
        slot.with(|slot| {
            let ExecutorSlot::Active(executor) = slot else {
                panic!("fn64 teardown_and_reset_session called after prepare_process_exit sealed the runtime");
            };
            executor.preflight_session_teardown();
        });
    });

    // 1. Disarm and release this thread's RDRAM write barrier before dropping
    //    backends or RDRAM so no page remains `PROT_READ` and its slot in the
    //    barrier table holds no stale pointers to reclaimed memory.
    #[cfg(feature = "recomp-rs")]
    {
        crate::recompiled::clean_handoff::clear_all();
        crate::write_barrier::guard::teardown();
    }

    // 2. Clear every raw pointer into guest coroutine stacks (`THREAD_CONTEXTS`
    //    and active-coroutine TLS cells) and reclaim all guest coroutines
    //    BEFORE dropping backends. Neither backend teardown nor `fn64-rdp`
    //    worker shutdown touches `Executor` or guest coroutine stacks, and
    //    reclaiming coroutines first guarantees that a worker panic re-raised
    //    by `ThreadedRenderBackend::drop` cannot leave suspended `extern "C"`
    //    coroutines behind in TLS to abort on thread exit.
    THREAD_CONTEXTS.with(|contexts| contexts.borrow_mut().clear());
    ACTIVE_YIELDER.with(|active| active.set(None));
    ACTIVE_THREAD_ID.with(|active| active.set(None));
    ACTIVE_RDRAM.with(|active| active.set(std::ptr::null_mut()));
    ACTIVE_LEGACY_RECOMP_CONTEXT.with(|active| active.set(None));

    let summary = EXECUTOR.with(|slot| {
        slot.with(|slot| {
            let ExecutorSlot::Active(executor) = slot else {
                unreachable!("executor verified active above");
            };
            // SAFETY:
            // 1. `ACTIVE_YIELDER` is `None`, `executor.running()` is `None`,
            //    and every stored pointer into a coroutine stack (`THREAD_CONTEXTS`,
            //    `ACTIVE_YIELDER`, `ACTIVE_LEGACY_RECOMP_CONTEXT`) was cleared above.
            // 2. No guest coroutine frame in `fn64-abi` holds a `RefMut`, lock
            //    guard, or other `Drop`-for-soundness invariant across
            //    `Yielder::suspend` (`HostCallCleanGuard`'s TLS counter is reset
            //    explicitly by `clean_handoff::clear_all()`).
            unsafe { executor.teardown_and_reset() }
        })
    });

    // 3. Stop and drop audio/render backends while `HostState` (including RDRAM
    //    and `device_fabric` for `ScheduledRawDpcTaskBatch::drop`) is still
    //    live, joining and terminating any `fn64-rdp` worker thread, and reset
    //    all task-dispatch TLS slots. Catch any re-raised worker panic so steps
    //    4 and 5 still complete before propagating it.
    let backend_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
        crate::task_dispatch::reset_task_dispatch_for_session,
    ));

    // 4. Reset `HostState` completely (including dropping `owned_runtime_rdram`,
    //    `DeviceFabric`, ROM/save/overlay/thread/timer state, and `recomp-rs`
    //    program handles).
    #[cfg(feature = "recomp-rs")]
    crate::recompiled::exception_forensics::reset_for_session();
    with_host(|host| *host = HostState::default());

    // 5. Reset every remaining session-scoped thread-local slot across
    //    `fn64-abi` and `fn64-runtime`.
    crate::si::reset_for_session();
    crate::pi::clear_deferred_dom2_save_resolver();
    crate::ai::reset_for_session();
    crate::ai_stages::reset_for_session();
    crate::vi::reset_for_session();
    crate::memory_rules::reset_for_session();
    crate::extension::reset_for_session();
    crate::system::reset_for_session();
    crate::pi::reset_device_advance_census_for_session();
    fn64_runtime::timing_census::reset_for_session();
    crate::render_observation::reset_for_session();
    crate::visual_checkpoint_observation::reset_for_session();
    crate::reset_backedge_budget();
    crate::guest_crash::reset_for_session();
    crate::reset_probe_sp_region_for_session();
    crate::debug_port::detach_for_session();
    reset_step_probes_for_session();
    #[cfg(feature = "recomp-rs")]
    crate::recompiled::reset_for_session();
    fn64_runtime::reset_unsupported_events();

    if let Err(payload) = backend_result {
        std::panic::resume_unwind(payload);
    }

    summary
}

/// Whether thread `id` has finished (its coroutine returned or was never
/// created) -- the harness's "has boot's thread 0 died" check.
pub fn is_thread_dead(id: ThreadId) -> bool {
    with_executor(|exec| exec.is_thread_dead(id))
}

/// Gfx/audio tasks submitted so far (`Executor::task_log`): every
/// `osSpTaskLoad_recomp` admission, plus every raw `SP_STATUS` kick that
/// started a task no shim admitted, classified from DMEM `0xfc0`. See
/// [`rsp_task_starts`] for the split by origin.
pub fn task_counts() -> (u64, u64) {
    with_executor(|exec| (exec.task_log().gfx_count(), exec.task_log().audio_count()))
}

/// RSP runs started so far, split by how they began.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct RspTaskStarts {
    /// Started by `osSpTaskStartGo_recomp`.
    pub shim: fn64_runtime::TaskStartCounts,
    /// Started by guest code clearing SP HALT through raw `SP_STATUS` MMIO,
    /// classified from the `OSTask` at DMEM `0xfc0`.
    pub raw_kick: fn64_runtime::TaskStartCounts,
}

impl RspTaskStarts {
    /// Graphics runs started by either path.
    pub fn gfx(&self) -> u64 {
        self.shim.gfx + self.raw_kick.gfx
    }

    /// Audio runs started by either path.
    pub fn audio(&self) -> u64 {
        self.shim.audio + self.raw_kick.audio
    }
}

pub fn rsp_task_starts() -> RspTaskStarts {
    with_executor(|exec| {
        let log = exec.task_log();
        RspTaskStarts {
            shim: log.starts(fn64_runtime::TaskStartOrigin::Shim),
            raw_kick: log.starts(fn64_runtime::TaskStartOrigin::RawKick),
        }
    })
}

/// RSP-interpreter and raw-DPC running totals, as
/// `(rsp_steps_gfx, rsp_steps_audio, rsp_entries, dpc_calls)`.
///
/// The same four counters `frame_census` samples at each VI field boundary,
/// re-exported because an out-of-crate harness measuring a different UNIT of
/// latency needs them at its own boundaries. `fn64-shell` samples per pump:
/// one pump is not one field, so the field census cannot answer what a slow
/// pump contains.
///
/// Four relaxed atomic loads, read unconditionally. When
/// `FN64_DPC_COPY_CENSUS` is unset every counter reads zero, which is the
/// true answer -- nothing was counted. A caller must report that as NOT ARMED
/// rather than as "the RSP interpreter did no work", which is the
/// check-that-cannot-fail error the census gates exist to keep visible.
pub fn dpc_census_running_totals() -> DpcCensusRunningTotals {
    let (rsp_steps_gfx, rsp_steps_audio, rsp_entries, dpc_calls) =
        crate::dpc_copy_census::running_totals();
    DpcCensusRunningTotals {
        rsp_steps_gfx,
        rsp_steps_audio,
        rsp_entries,
        dpc_calls,
    }
}

/// [`dpc_census_running_totals`]'s result: RSP-interpreter and raw-DPC
/// running totals as of the call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DpcCensusRunningTotals {
    pub rsp_steps_gfx: u64,
    pub rsp_steps_audio: u64,
    pub rsp_entries: u64,
    pub dpc_calls: u64,
}

/// Always-on monotonic guest-resume epoch. Release evidence uses this instead
/// of optional trace length to prove no coroutine ran after a VI boundary.
pub fn executor_resume_epoch() -> u64 {
    with_executor(|exec| exec.resume_epoch())
}

/// Copy the full recorded trace out as an owned `Vec` -- the harness's
/// entry point for emitting `docs/DESIGN.md` section 4's shared
/// `TraceEvent` stream to a file.
pub fn copy_trace() -> Vec<fn64_runtime::TraceEvent> {
    with_executor(|exec| exec.trace().to_vec())
}

/// Number of retained diagnostic executor events without cloning them.
pub fn trace_len() -> usize {
    with_executor(|exec| exec.trace().len())
}

/// Enable or disable differential event capture. This controls diagnostics
/// only; emulated scheduling and peripheral behavior are unchanged.
pub fn set_trace_enabled(enabled: bool) {
    with_executor(|exec| exec.set_trace_enabled(enabled));
}

/// Arm incremental crash-safe trace flushing -- every trace event recorded
/// from this call onward is appended+flushed to `path` immediately, not
/// just buffered in memory for `copy_trace`'s end-of-run snapshot. Call
/// this BEFORE booting thread 0, so a SIGSEGV/abort mid-boot still leaves
/// every event up to the crash on disk. See
/// `fn64_runtime::TraceLog::set_sink_file`'s doc comment for the incident
/// (WM2000 rung-3 frontier) this fixes.
pub fn set_trace_sink_file(path: &str) -> std::io::Result<()> {
    with_executor(|exec| exec.set_trace_sink_file(path))
}

/// The executor's current virtual-clock reading.
pub fn emulated_now() -> fn64_runtime::EmulatedInstant {
    fn64_runtime::EmulatedInstant::new(with_executor(|exec| exec.sim_time()))
}

/// Legacy scalar view of [`emulated_now`]. New host scheduling code should
/// retain the instant type until an ABI or diagnostic serialization boundary.
pub fn sim_time() -> u64 {
    emulated_now().get()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;
    use sha2::Digest;

    fn reset_evidence_owners() {
        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        with_host(|host| *host = HostState::default());
    }

    #[cfg(feature = "dynamic-mapped-runtime")]
    #[test]
    fn a_tlb_mapped_running_thread_global_installs_once_it_translates() {
        reset_evidence_owners();
        set_guest_running_thread_global(0xc004_7a00);
        assert_eq!(with_host(|host| host.guest_running_thread_global), None);

        assert_eq!(install_mapped_running_thread_global(|_| None), None);
        assert_eq!(
            install_mapped_running_thread_global(|vaddr| {
                assert_eq!(vaddr, 0xc004_7a00);
                Some(0x4_7a00)
            }),
            Some((0xc004_7a00, 0x4_7a00))
        );
        assert_eq!(
            with_host(|host| host.guest_running_thread_global),
            Some(RdramAddr::from_offset(0x4_7a00))
        );
        assert_eq!(install_mapped_running_thread_global(|_| Some(0)), None);
        reset_evidence_owners();
    }

    #[test]
    fn scheduler_mirror_publishes_registered_guest_osthread_pointer() {
        reset_evidence_owners();
        let storage = crate::test_support::process_lifetime_rdram_with_len(0x1000);
        unsafe { register_process_rdram(storage.as_mut_ptr(), storage.len()) };
        set_guest_running_thread_global(0x8000_0100);
        with_host(|host| {
            host.thread_handle_vrams.insert(7, 0x8000_0280);
        });

        mirror_guest_running_thread(7);

        assert_eq!(
            fn64_runtime::RdramView::from_storage(&storage).read_u32(RdramAddr::from_offset(0x100)),
            0x8000_0280
        );
    }

    #[test]
    fn registered_physical_rdram_copy_is_complete_and_logical() {
        reset_evidence_owners();
        assert_eq!(copy_registered_physical_rdram_logical(), None);

        let mut storage = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE + 16];
        fn64_runtime::RdramViewMut::from_storage(&mut storage)
            .write_u32(RdramAddr::from_offset(0), 0x0123_4567);
        fn64_runtime::RdramViewMut::from_storage(&mut storage).write_u32(
            RdramAddr::from_offset(fn64_runtime::rdram::DEFAULT_RDRAM_SIZE as u32 - 4),
            0x89ab_cdef,
        );
        unsafe { register_process_rdram(storage.as_mut_ptr(), storage.len()) };

        let logical = copy_registered_physical_rdram_logical().unwrap();
        assert_eq!(logical.len(), fn64_runtime::rdram::DEFAULT_RDRAM_SIZE);
        assert_eq!(&logical[..4], &[0x01, 0x23, 0x45, 0x67]);
        assert_eq!(
            &logical[fn64_runtime::rdram::DEFAULT_RDRAM_SIZE - 4..],
            &[0x89, 0xab, 0xcd, 0xef]
        );

        reset_evidence_owners();
    }

    #[test]
    #[should_panic(expected = "does not cover the required 0x800000-byte physical device")]
    fn registered_physical_rdram_copy_rejects_partial_registration() {
        reset_evidence_owners();
        let storage = crate::test_support::process_lifetime_rdram_with_len(
            fn64_runtime::rdram::DEFAULT_RDRAM_SIZE - 4,
        );
        unsafe { register_process_rdram(storage.as_mut_ptr(), storage.len()) };
        let _ = copy_registered_physical_rdram_logical();
    }

    fn populated_host_snapshot(
        reverse_hash_insertions: bool,
        rdram: &mut [u8],
    ) -> AbiHostEvidenceSnapshot {
        reset_evidence_owners();
        crate::load_rom_with_fixed_pi_latency(vec![0x12, 0x34, 0x56, 0x78], 7);
        let section = crate::register_recompiled_section(0x1000, 0x8080_0000, 0x200);
        crate::set_section_loaded(section);
        crate::set_cart_rom_handle_vram(0x8000_1000);
        crate::set_flash_handle_vram(0x8000_1100);
        crate::configure_leo_disk(crate::LeoDiskConfig {
            handle_vram: 0x8000_1200,
            latency: 3,
            page_size: 4,
            release: 2,
            pulse_width: 5,
        });
        crate::set_debug_hardware(crate::DebugHardware::Kmc);
        with_host(|host| {
            host.runtime_rdram = rdram.as_mut_ptr();
            host.runtime_rdram_len = rdram.len();
            let mut install = |first: bool| {
                if first {
                    host.rsp_boot_images.insert(0x300, vec![3, 2, 1]);
                    host.thread_handles.insert(0x80, 8);
                    host.thread_guest_ids.insert(8, 0x18);
                    host.timer_handles.insert(0x180, 18);
                } else {
                    host.rsp_boot_images.insert(0x100, vec![1, 2, 3, 4]);
                    host.thread_handles.insert(0x40, 4);
                    host.thread_guest_ids.insert(4, 0x14);
                    host.timer_handles.insert(0x140, 14);
                }
            };
            install(reverse_hash_insertions);
            install(!reverse_hash_insertions);
            host.next_synthetic_thread_id = 0xF000_0042;
        });
        host_evidence_snapshot()
    }

    #[test]
    fn peripheral_evidence_accessor_combines_executor_and_manager_owners() {
        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        with_host(|host| *host = HostState::default());
        let rdram = crate::test_support::process_lifetime_rdram_with_len(0x1000);
        unsafe { register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
        crate::si::set_controller_port_state(
            0,
            fn64_runtime::PortState::StandardControllerRumblePak,
        );
        crate::si::set_controller_state(0, 0x9000, -12, 34);
        with_executor(|executor| executor.set_rumble(0, true).unwrap());
        with_host(|host| {
            let pi_request = PiDmaRequest {
                direction: DmaDirection::ToRdram,
                dram_addr: RdramAddr::from_offset(0x20),
                device: fn64_runtime::PiDeviceAddress::RomOffset(0),
                len: 0x20,
            };
            host.pending_pi_completions.push_back(PendingPiCompletion {
                request: pi_request,
                rdram: rdram.as_mut_ptr(),
                rdram_len: rdram.len(),
                owner: crate::PendingPiCompletionOwner::Managed {
                    ret_queue: Some(RdramAddr::from_offset(0x80)),
                    ret_mesg: 7,
                },
                bytes_committed: false,
            });
            host.pending_si_completion = Some(PendingSiCompletion {
                request: fn64_runtime::SiDmaRequest {
                    kind: fn64_runtime::SiDmaKind::ControllerRead,
                    dram_addr: RdramAddr::from_offset(0x40),
                },
                owner: PendingSiCompletionOwner::ProcessRdram {
                    rdram: rdram.as_mut_ptr(),
                    rdram_len: rdram.len(),
                },
            });
            host.pending_vi_mode = Some(PendingViMode {
                registers: [1; 14],
                fields: [[2; 5], [3; 5]],
            });
            host.pending_vi_x_scale = Some(0.5);
            host.active_vi_y_scale = 0.75;
        });

        let snapshot = peripherals_evidence_snapshot();
        assert_eq!(
            snapshot.peripherals.pif.ports[0],
            fn64_runtime::PortState::StandardControllerRumblePak
        );
        assert_eq!(snapshot.peripherals.pif.inputs[0].button, 0x9000);
        assert!(snapshot.peripherals.pif.rumble_on[0]);
        assert_eq!(snapshot.vi.pending_mode.unwrap().registers, [1; 14]);
        assert_eq!(snapshot.vi.pending_x_scale_bits, Some(0.5f32.to_bits()));
        assert_eq!(snapshot.vi.active_y_scale_bits, 0.75f32.to_bits());
        assert_eq!(snapshot.pending_pi_completions.len(), 1);
        assert_eq!(snapshot.pending_pi_completions[0].rdram_len, 0x1000);
        assert_eq!(
            snapshot.pending_si_completion.unwrap().owner,
            PendingSiCompletionOwnerEvidenceSnapshot::ProcessRdram { rdram_len: 0x1000 }
        );
        with_host(|host| *host = HostState::default());
        with_executor(|executor| *executor = fn64_runtime::Executor::new());
    }

    #[test]
    fn host_evidence_is_hash_insertion_order_and_pointer_independent() {
        let mut rdram_a = vec![0xAA; 0x2000];
        let mut rdram_b = vec![0x55; 0x2000];
        assert_ne!(rdram_a.as_mut_ptr(), rdram_b.as_mut_ptr());

        let forward = populated_host_snapshot(false, &mut rdram_a);
        let reverse = populated_host_snapshot(true, &mut rdram_b);
        assert_eq!(forward, reverse);
        assert_eq!(
            forward
                .rsp_boot_images
                .iter()
                .map(|image| image.rdram_offset)
                .collect::<Vec<_>>(),
            vec![0x100, 0x300]
        );
        assert_eq!(forward.rsp_boot_images[0].bytes, vec![1, 2, 3, 4]);
        assert_eq!(
            forward
                .thread_handles
                .iter()
                .map(|entry| entry.osthread_offset)
                .collect::<Vec<_>>(),
            vec![0x40, 0x80]
        );
        assert_eq!(
            forward
                .thread_guest_ids
                .iter()
                .map(|entry| entry.executor_thread_id)
                .collect::<Vec<_>>(),
            vec![4, 8]
        );
        assert_eq!(
            forward
                .timer_handles
                .iter()
                .map(|entry| entry.ostimer_offset)
                .collect::<Vec<_>>(),
            vec![0x140, 0x180]
        );
        assert_eq!(
            forward.registered_rdram,
            RegisteredRdramEvidenceSnapshot {
                present: true,
                byte_len: 0x2000,
            }
        );
    }

    #[test]
    fn host_evidence_covers_each_abi_owned_field_family() {
        reset_evidence_owners();
        let mut previous = host_evidence_snapshot();
        assert!(!previous.rom_installed);
        assert_eq!(previous.installed_rom, None);

        crate::load_rom_with_fixed_pi_latency(vec![0x10, 0x20, 0x30], 2);
        let mut current = host_evidence_snapshot();
        assert_ne!(current, previous);
        assert_eq!(
            current.installed_rom,
            Some(InstalledRomEvidenceSnapshot {
                byte_len: 3,
                sha256: sha2::Sha256::digest([0x10, 0x20, 0x30]).into(),
            })
        );
        previous = current;

        crate::load_rom_with_fixed_pi_latency(vec![0x10, 0x20, 0x31], 2);
        current = host_evidence_snapshot();
        assert_ne!(current, previous);
        assert_eq!(current.installed_rom.unwrap().byte_len, 3);
        previous = current;

        with_executor(|executor| {
            executor.set_controller_input(
                0,
                fn64_runtime::ContInput {
                    button: 0x8000,
                    stick_x: -3,
                    stick_y: 4,
                },
            )
        });
        current = host_evidence_snapshot();
        assert_ne!(current, previous);
        previous = current;

        crate::set_flash_identity(crate::FlashIdentity {
            flash_type: 0x1020_3040,
            flash_maker: 0x5060_7080,
        });
        current = host_evidence_snapshot();
        assert_ne!(current, previous);
        previous = current;

        crate::register_recompiled_section(0x2000, 0x8080_0000, 0x400);
        current = host_evidence_snapshot();
        assert_ne!(current, previous);
        previous = current;

        with_host(|host| {
            host.rsp_boot_images.insert(0x80, vec![0xDE, 0xAD]);
        });
        current = host_evidence_snapshot();
        assert_ne!(current, previous);
        previous = current;

        crate::set_cart_rom_handle_vram(0x8000_2000);
        current = host_evidence_snapshot();
        assert_ne!(current, previous);
        previous = current;

        crate::set_flash_handle_vram(0x8000_2100);
        current = host_evidence_snapshot();
        assert_ne!(current, previous);
        previous = current;

        crate::configure_leo_disk(crate::LeoDiskConfig {
            handle_vram: 0x8000_2200,
            latency: 1,
            page_size: 2,
            release: 3,
            pulse_width: 4,
        });
        current = host_evidence_snapshot();
        assert_ne!(current, previous);
        previous = current;

        with_host(|host| {
            host.thread_handles.insert(0x40, 7);
        });
        current = host_evidence_snapshot();
        assert_ne!(current, previous);
        previous = current;

        with_host(|host| {
            host.thread_guest_ids.insert(7, 0x77);
        });
        current = host_evidence_snapshot();
        assert_ne!(current, previous);
        previous = current;

        with_host(|host| {
            host.timer_handles.insert(0x80, 9);
        });
        current = host_evidence_snapshot();
        assert_ne!(current, previous);
        previous = current;

        with_host(|host| host.next_synthetic_thread_id = 0xF000_0010);
        current = host_evidence_snapshot();
        assert_ne!(current, previous);
        previous = current;

        let rdram = crate::test_support::process_lifetime_rdram_with_len(0x400);
        unsafe { register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
        current = host_evidence_snapshot();
        assert_ne!(current, previous);
        previous = current;

        crate::set_debug_hardware(crate::DebugHardware::Isv);
        current = host_evidence_snapshot();
        assert_ne!(current, previous);
        previous = current;

        with_host(|host| host.ai_next_buffer_bug_flag = true);
        current = host_evidence_snapshot();
        assert_ne!(current, previous);
    }

    #[test]
    fn host_evidence_excludes_diagnostic_and_operation_logs() {
        reset_evidence_owners();
        let before = host_evidence_snapshot();
        with_host(|host| {
            host.debug_packets.push(crate::DebugPacket {
                packet_type: 1,
                bytes: vec![1, 2, 3],
            });
            host.save_operations.push(fn64_runtime::SaveOperationEvent {
                at: Cycles::new(5),
                device: fn64_runtime::SaveType::SramBanked,
                operation: fn64_runtime::SaveOperationKind::Write,
                offset: 8,
                len: 4,
            });
            host.controller_operations
                .push(fn64_runtime::ControllerOperationEvent {
                    at: Cycles::new(6),
                    port: 1,
                    device: fn64_runtime::ControllerOperationDevice::TransferPak,
                    operation: fn64_runtime::ControllerOperationKind::Read,
                });
            host.native_execution_destinations
                .push(NativeExecutionDestinationEvent {
                    at: Cycles::new(7),
                    destination: NativeExecutionDestination {
                        section_index: 2,
                        function_offset: 0x40,
                        link_vram: 0x8080_0040,
                    },
                });
        });
        assert_eq!(host_evidence_snapshot(), before);
    }

    #[test]
    fn process_rdram_registration_updates_the_shared_runtime_owner() {
        reset_evidence_owners();
        let bytes = crate::test_support::process_lifetime_rdram_with_len(0x100);
        with_host(|host| {
            host.native_execution_destinations
                .push(NativeExecutionDestinationEvent {
                    at: Cycles::new(1),
                    destination: NativeExecutionDestination {
                        section_index: 0,
                        function_offset: 0,
                        link_vram: 0x8000_0000,
                    },
                });
        });

        unsafe { register_process_rdram(bytes.as_mut_ptr(), bytes.len()) };

        with_host(|host| {
            assert_eq!(host.runtime_rdram, bytes.as_mut_ptr());
            assert_eq!(host.runtime_rdram_len, bytes.len());
            assert!(host.native_execution_destinations.is_empty());
        });

        unsafe { register_process_rdram(bytes.as_mut_ptr(), bytes.len()) };
    }

    #[test]
    fn process_rdram_registration_rejects_a_replacement_allocation() {
        reset_evidence_owners();
        let first = crate::test_support::process_lifetime_rdram_with_len(0x100);
        let mut replacement = vec![0u8; 0x100];
        unsafe { register_process_rdram(first.as_mut_ptr(), first.len()) };

        let rejected = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            register_process_rdram(replacement.as_mut_ptr(), replacement.len());
        }));
        assert!(rejected.is_err());
        with_host(|host| {
            assert_eq!(host.runtime_rdram, first.as_mut_ptr());
            assert_eq!(host.runtime_rdram_len, first.len());
        });
    }

    #[test]
    fn shared_deadline_selects_os_timers_and_orders_device_edges_first_on_ties() {
        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        crate::load_rom_with_fixed_pi_latency(vec![0; 0x100], 1);
        crate::test_support::install_complete_render_backend(0);
        let queue = RdramAddr::from_offset(0x100);
        with_executor(|executor| {
            executor.create_mesg_queue(queue, 2);
            executor.set_event_mesg(fn64_runtime::executor::OS_EVENT_VI, queue, 0x31);
            executor.set_timer(10, 0, queue, 0x32, 1);
        });
        crate::vi::arm_vi_retrace(10);

        assert_eq!(next_device_deadline(), Some(10));
        advance_virtual_time(10);
        with_executor(|executor| {
            assert_eq!(
                executor.recv_mesg(0, queue, false),
                fn64_runtime::RecvMesgOutcome::Delivered(0x31),
                "a VI device edge at a shared deadline is injected before the OS timer"
            );
            assert_eq!(
                executor.recv_mesg(0, queue, false),
                fn64_runtime::RecvMesgOutcome::Delivered(0x32)
            );
        });
    }

    #[test]
    fn renderer_settlement_restarts_at_a_new_earlier_device_deadline() {
        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        crate::load_rom_with_fixed_pi_latency(vec![0; 0x100], 1);
        crate::test_support::install_complete_render_backend(0);
        let queue = RdramAddr::from_offset(0x140);
        const OS_EVENT_DP: u32 = 9;
        with_executor(|executor| {
            executor.create_mesg_queue(queue, 2);
            executor.set_event_mesg(OS_EVENT_DP, queue, 0x41);
            executor.set_event_mesg(fn64_runtime::executor::OS_EVENT_VI, queue, 0x42);
        });
        crate::vi::arm_vi_retrace(10);

        let mut candidates = Vec::new();
        let mut inserted = false;
        let vi_ticks = commit_time_target_with_settle(10, |candidate| {
            candidates.push((candidate, sim_time()));
            if !inserted {
                assert_eq!(candidate, 10, "VI is the original selected boundary");
                inserted = true;
                crate::pi::start_live_dp_full_sync().unwrap();
            }
        })
        .expect("re-anchored settle succeeds");

        assert_eq!(candidates, [(10, 0), (1, 0), (10, 1)]);
        assert_eq!(vi_ticks, 1);
        assert_eq!(sim_time(), 10);
        with_executor(|executor| {
            assert_eq!(
                executor.recv_mesg(0, queue, false),
                fn64_runtime::RecvMesgOutcome::Delivered(0x41),
                "the inserted DP edge must commit before the selected VI edge"
            );
            assert_eq!(
                executor.recv_mesg(0, queue, false),
                fn64_runtime::RecvMesgOutcome::Delivered(0x42)
            );
        });
    }

    /// Each pass starts another transfer that completes in the same cycle.
    #[cfg(feature = "recomp-rs")]
    #[test]
    #[should_panic(expected = "cycle 0 never becomes quiet: deadline 0 is still due")]
    fn a_cycle_that_feeds_itself_traps_on_the_issue_clock() {
        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        crate::load_rom(vec![0; 0x100]);
        with_host(|host| {
            host.device_fabric = fn64_runtime::DeviceFabric::new(
                fn64_runtime::PiDma::new(fn64_runtime::InMemoryRom::new(vec![0; 0x100])),
                crate::LivePiTiming::Fixed(fn64_runtime::FixedPiTiming(
                    fn64_runtime::Cycles::ZERO,
                )),
            );
        });
        fn64_cpu_runtime::cpi::set_issue_timing(Some(
            fn64_cpu_runtime::cpi::TransferPolicy::Carry,
        ));
        let mut ram = vec![0u8; 0x100];
        let ram = ram.as_mut_ptr();
        let _ = commit_time_target_with_settle(0, |_| {
            for _ in 0..2 {
                assert!(crate::pi::start_raw_pi_dma(
                    ram,
                    fn64_runtime::DmaDirection::ToRdram,
                    RdramAddr::from_offset(0),
                    fn64_runtime::PiDeviceAddress::RomOffset(0),
                    8,
                    "endless chain test",
                ));
            }
        });
    }

    #[test]
    fn instruction_checkpoint_commits_device_before_timer_before_resume() {
        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        crate::load_rom_with_fixed_pi_latency(vec![0; 0x100], 1);
        crate::test_support::install_complete_render_backend(0);
        let queue = RdramAddr::from_offset(0x100);
        with_executor(|executor| {
            executor.create_mesg_queue(queue, 2);
            executor.set_event_mesg(fn64_runtime::executor::OS_EVENT_VI, queue, 0x41);
            executor.set_timer(10, 0, queue, 0x42, 1);
            executor.create_thread(1, 1, |yielder, _| {
                let _ = yielder.suspend(fn64_runtime::Yield::InstructionCheckpoint {
                    instructions: 10,
                    stall_cycles: 0,
                    preemption: fn64_runtime::CheckpointPreemption::Interruptible,
                });
            });
            executor.start_thread(1);
        });
        crate::vi::arm_vi_retrace(10);

        assert!(run_one_step());
        assert_eq!(sim_time(), 10);
        with_executor(|executor| {
            assert_eq!(
                executor.recv_mesg(0, queue, false),
                fn64_runtime::RecvMesgOutcome::Delivered(0x41),
                "checkpoint-arrival VI must commit before the equal-cycle timer"
            );
            assert_eq!(
                executor.recv_mesg(0, queue, false),
                fn64_runtime::RecvMesgOutcome::Delivered(0x42)
            );
        });
    }

    #[test]
    fn instruction_checkpoint_walks_intermediate_deadlines_in_chronological_order() {
        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        crate::load_rom_with_fixed_pi_latency(vec![0; 0x100], 1);
        crate::test_support::install_complete_render_backend(0);
        let queue = RdramAddr::from_offset(0x180);
        with_executor(|executor| {
            executor.create_mesg_queue(queue, 4);
            executor.set_event_mesg(fn64_runtime::executor::OS_EVENT_VI, queue, 0x51);
            executor.set_timer(20, 0, queue, 0x52, 1);
            executor.create_thread(1, 1, |yielder, _| {
                let _ = yielder.suspend(fn64_runtime::Yield::InstructionCheckpoint {
                    instructions: 30,
                    stall_cycles: 0,
                    preemption: fn64_runtime::CheckpointPreemption::Interruptible,
                });
            });
            executor.start_thread(1);
        });
        crate::vi::arm_vi_retrace(10);

        assert!(run_one_step());
        assert_eq!(sim_time(), 30);
        with_executor(|executor| {
            for expected in [0x51, 0x51, 0x52, 0x51] {
                assert_eq!(
                    executor.recv_mesg(0, queue, false),
                    fn64_runtime::RecvMesgOutcome::Delivered(expected)
                );
            }
        });
    }

    /// Regression: `arm_fpr_alias` must make an odd-register `mtc1` (which
    /// generated C emits as `ctx->f_odd[(N-1)*2] = value`) land in the HIGH
    /// 32-bit word of register N's even partner (FR=0 lane), not fault
    /// through a null `f_odd`. This was the OoT-boot SIGSEGV-at-0x40 in
    /// `guLookAtHiliteF` (funcs_57.c:4519, `mtc1 $at, $f9`): `f_odd` was
    /// left null by `zeroed()`, so `f_odd[16]` dereferenced 0x40.
    ///
    /// Verified to fail against the bug: comment out the `arm_fpr_alias()`
    /// call below and the test segfaults on the null-pointer write (exactly
    /// the boot fault) instead of asserting.
    #[test]
    fn arm_fpr_alias_routes_odd_mtc1_to_even_partner_high_word() {
        // The context must live at a stable address for the whole test --
        // `arm_fpr_alias` stores a self-referential pointer. Box it so the
        // pointer stays valid across the field reads below.
        let mut ctx = Box::new(ctx_zeroed());
        ctx.arm_fpr_alias();

        // Distinguishable per-register sentinels so an off-by-one landing in
        // the wrong register (or the wrong 32-bit lane) is caught, not just a
        // "didn't crash" pass.
        // Generated C for `mtc1 <val>, $fN` (N odd): ctx->f_odd[(N-1)*2] = val
        let cases: &[(usize, u32)] = &[(9, 0xDEAD_0009), (7, 0xBEEF_0007), (17, 0xCAFE_0017)];
        for &(n, val) in cases {
            // Safety: f_odd was just armed to point into this context's own
            // fpr file; the index math mirrors the generated C exactly.
            unsafe {
                *ctx.f_odd.add((n - 1) * 2) = val;
            }
        }

        // $f9's bits alias f8's high word (byte 0x44 == &f0.u32h + 0x40).
        assert_eq!(unsafe { ctx.f8.u32_halves.1 }, 0xDEAD_0009, "f9 -> f8.u32h");
        // $f7 -> f6.u32h; $f17 -> f16.u32h.
        assert_eq!(unsafe { ctx.f6.u32_halves.1 }, 0xBEEF_0007, "f7 -> f6.u32h");
        assert_eq!(
            unsafe { ctx.f16.u32_halves.1 },
            0xCAFE_0017,
            "f17 -> f16.u32h"
        );

        // The LOW words of those even partners (their own $fN even-register
        // value) must be untouched -- proves the write hit the odd lane, not
        // the even register.
        assert_eq!(unsafe { ctx.f8.u32_halves.0 }, 0, "f8 low word untouched");
        assert_eq!(unsafe { ctx.f6.u32_halves.0 }, 0, "f6 low word untouched");
        assert_eq!(unsafe { ctx.f16.u32_halves.0 }, 0, "f16 low word untouched");
    }

    #[test]
    fn retrace_progress_raises_the_shared_mi_vi_source() {
        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        crate::load_rom_with_fixed_pi_latency(vec![0; 0x100], 1);
        crate::test_support::install_complete_render_backend(0);
        crate::pi::set_mi_interrupt_mask(fn64_runtime::InterruptSource::Vi.bit());
        crate::vi::arm_vi_retrace(10);

        advance_virtual_time(10);
        let pending = crate::pi::read_live_device_mmio(0xFFFF_FFFF_A430_0008).unwrap();
        assert_ne!(pending & fn64_runtime::InterruptSource::Vi.bit(), 0);
        assert!(crate::pi::cpu_interrupt_pending());
    }

    #[test]
    fn vi_retrace_latches_state_and_mi_before_both_message_paths() {
        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        crate::load_rom_with_fixed_pi_latency(vec![0; 0x100], 1);
        crate::test_support::install_complete_render_backend(0);
        let os_queue = RdramAddr::from_offset(0x100);
        let manager_queue = RdramAddr::from_offset(0x200);
        let framebuffer = RdramAddr::from_offset(0x30_0000);
        with_executor(|executor| {
            executor.create_mesg_queue(os_queue, 1);
            executor.create_mesg_queue(manager_queue, 1);
            executor.set_event_mesg(fn64_runtime::executor::OS_EVENT_VI, os_queue, 0x31);
            executor.vi_set_event(manager_queue, 0x32, 1);
            executor.vi_swap_buffer(framebuffer);
        });
        crate::vi::arm_vi_retrace(10);

        assert_eq!(advance_virtual_time(9).vi_retrace_ticks(), 0);
        assert!(!with_host(|host| host
            .device_fabric
            .interrupt_pending(fn64_runtime::InterruptSource::Vi)));
        with_executor(|executor| {
            assert_eq!(executor.vi().current_framebuffer, None);
            assert_eq!(
                executor.recv_mesg(99, os_queue, false),
                fn64_runtime::RecvMesgOutcome::WouldBlock
            );
            assert_eq!(
                executor.recv_mesg(99, manager_queue, false),
                fn64_runtime::RecvMesgOutcome::WouldBlock
            );
        });

        assert_eq!(advance_virtual_time(10).vi_retrace_ticks(), 1);
        assert!(with_host(|host| host
            .device_fabric
            .interrupt_pending(fn64_runtime::InterruptSource::Vi)));
        with_executor(|executor| {
            assert_eq!(executor.vi().current_framebuffer, Some(framebuffer));
            assert_eq!(
                executor.recv_mesg(99, os_queue, false),
                fn64_runtime::RecvMesgOutcome::Delivered(0x31)
            );
            assert_eq!(
                executor.recv_mesg(99, manager_queue, false),
                fn64_runtime::RecvMesgOutcome::Delivered(0x32)
            );
        });
    }

    #[test]
    fn virtual_time_advance_counts_every_overdue_vi_retrace() {
        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        crate::load_rom_with_fixed_pi_latency(vec![0; 0x100], 1);
        crate::test_support::install_complete_render_backend(0);
        crate::vi::arm_vi_retrace(10);

        assert_eq!(advance_virtual_time(35).vi_retrace_ticks(), 3);
        assert_eq!(crate::next_vi_deadline(), Some(40));
    }

    #[cfg(feature = "recomp-rs")]
    #[test]
    fn teardown_and_reset_session_clears_recompiled_and_cpu_runtime_tls_hooks() {
        fn dummy_lookup(_vram: u32) -> Option<fn64_cpu_runtime::RecompFunc> {
            None
        }
        fn dummy_pause() {}
        fn dummy_resident(_section: usize) -> bool {
            false
        }
        fn dummy_mmio_read(_vaddr: u64) -> Option<u32> {
            None
        }
        fn dummy_mmio_write(_vaddr: u64, _value: u32) -> bool {
            false
        }
        fn dummy_read_observer(_event: fn64_cpu_runtime::GuestReadEvent) {}
        fn dummy_write_observer(_event: fn64_cpu_runtime::GuestWriteEvent) {}
        fn dummy_boundary_observer(
            _event: fn64_cpu_runtime::GuestWriteEvent,
        ) -> fn64_cpu_runtime::GuestWriteBoundary {
            fn64_cpu_runtime::GuestWriteBoundary::Continue
        }
        fn dummy_unsupported(_context: &str) {}
        fn dummy_entry(_id: fn64_cpu_runtime::TranslatedFunctionIdentity) {}
        fn dummy_activation(_obs: &fn64_cpu_runtime::BackedGenerationActivationObservationV1) {}

        let _ = teardown_and_reset_session();
        fn64_cpu_runtime::set_host_lookup(Some(dummy_lookup));
        fn64_cpu_runtime::set_host_pause(Some(dummy_pause));
        fn64_cpu_runtime::set_host_section_resident(Some(dummy_resident));
        fn64_cpu_runtime::set_mmio_hooks(Some(dummy_mmio_read), Some(dummy_mmio_write));
        fn64_cpu_runtime::set_read_observer(Some(dummy_read_observer));
        fn64_cpu_runtime::set_write_observer(Some(dummy_write_observer));
        fn64_cpu_runtime::set_guest_write_boundary_observer(Some(dummy_boundary_observer));
        fn64_cpu_runtime::set_unsupported_observer(Some(dummy_unsupported));
        fn64_cpu_runtime::set_function_entry_observer(Some(dummy_entry));
        fn64_cpu_runtime::set_backed_generation_activation_observer_v1(Some(dummy_activation));
        crate::recompiled::clean_handoff::arm_proven_clean_for_next_reconcile();
        crate::recompiled::clean_handoff::set_post_yield_executor_clean(true);

        let _ = teardown_and_reset_session();

        assert!(fn64_cpu_runtime::set_host_lookup(None).is_none());
        assert!(fn64_cpu_runtime::set_host_pause(None).is_none());
        assert!(fn64_cpu_runtime::set_host_section_resident(None).is_none());
        assert_eq!(fn64_cpu_runtime::set_mmio_hooks(None, None), (None, None));
        assert!(fn64_cpu_runtime::set_read_observer(None).is_none());
        assert!(fn64_cpu_runtime::set_write_observer(None).is_none());
        assert!(fn64_cpu_runtime::set_guest_write_boundary_observer(None).is_none());
        assert!(fn64_cpu_runtime::set_unsupported_observer(None).is_none());
        assert!(fn64_cpu_runtime::set_function_entry_observer(None).is_none());
        assert!(fn64_cpu_runtime::set_backed_generation_activation_observer_v1(None).is_none());
        assert!(!fn64_cpu_runtime::take_executable_write_boundary());
        assert!(!crate::recompiled::clean_handoff::take_proven_clean_for_next_reconcile());
        assert!(!crate::recompiled::clean_handoff::is_post_yield_executor_clean());
    }
}

/// Running totals for the raw-DPC SESSION phase split, for per-pump sampling.
///
/// `(plan_ns, finalize_ns, execute_ns, commit_ns, submissions)`. Exported for
/// the same reason `dpc_census_running_totals` is: `fn64-shell` samples per
/// PUMP, and one pump is not one VI field, so an at-exit total cannot answer
/// what a slow pump contains.
///
/// Five relaxed atomic loads, read unconditionally. When
/// `FN64_SESSION_PHASE_CENSUS` is unset every counter reads zero, which is
/// the true answer -- nothing was counted. A caller must report that as NOT
/// ARMED rather than as "these phases cost nothing", which is the
/// check-that-cannot-fail error the census gates exist to keep visible.
pub fn session_phase_running_totals() -> SessionPhaseTotals {
    let (plan_ns, finalize_ns, execute_ns, commit_ns, submissions) =
        crate::session_phase_census::running_totals();
    SessionPhaseTotals {
        plan_ns,
        finalize_ns,
        execute_ns,
        commit_ns,
        submissions,
    }
}

/// [`session_phase_running_totals`]'s result: the raw-DPC SESSION phase
/// split's running totals as of the call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SessionPhaseTotals {
    pub plan_ns: u64,
    pub finalize_ns: u64,
    pub execute_ns: u64,
    pub commit_ns: u64,
    pub submissions: u64,
}

mod simulation_digest {
    use super::*;
    use fn64_runtime::*;
    use sha2::{Digest, Sha256};

    pub use fn64_runtime::SimulationStateDigest;

    #[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
    pub enum SimulationStateDigestError {
        #[error("a simulation state digest requires an authoritative controller input gate")]
        NoAuthoritativeInput,
        #[error(transparent)]
        Waiting(#[from] ControllerInputWait),
        #[error("authoritative controller input failed: {0}")]
        InputFailed(InputSourceError),
        #[error("the simulation has not reached a committed time boundary")]
        UncommittedBoundary,
        #[error("executor state is inconsistent at the simulation boundary: {0:?}")]
        ExecutorInvariant(ExecutorControlInvariantError),
        #[error("simulation digest requires registered physical RDRAM")]
        NoRdram,
        #[error("registered RDRAM only covers {byte_len} bytes of physical memory")]
        IncompleteRdram { byte_len: usize },
        #[error("a renderer transaction is still in flight at the simulation boundary")]
        RendererInFlight,
        #[error("an RSP interpreter phase is still in flight at the simulation boundary")]
        RspInFlight,
    }

    /// Compare committed guest state between peers using the same simulation
    /// policy. Call after the host pump returns, at the same virtual time on
    /// both peers. The observation never advances time or queries the source.
    pub fn simulation_state_digest() -> Result<SimulationStateDigest, SimulationStateDigestError> {
        use SimulationStateDigestError::*;

        let mut state = Encoding::default();
        crate::si::with_committed_poll_gate(|gate| {
            state.field(gate.session().as_bytes());
            state.field(&gate.ports());
            state.field(&gate.next_ordinal());
            state.field(&ControllerPort::ALL.map(|port| gate.port_read_ordinal(port)));
            state.field(&gate.last_committed());
            state.field(&gate.committed_polls());
        })?;
        if ACTIVE_YIELDER.with(|active| active.get().is_some()) {
            return Err(UncommittedBoundary);
        }

        let executor = with_executor(|executor| {
            match executor.validate_control_evidence_invariants() {
                Ok(()) => {}
                Err(ExecutorControlInvariantError::UncommittedTimeTarget(_)) => {
                    return Err(UncommittedBoundary);
                }
                Err(error) => return Err(ExecutorInvariant(error)),
            }
            Ok::<_, SimulationStateDigestError>(executor.control_evidence_snapshot())
        })?;
        if executor.running != ExecutorRunningEvidenceSnapshot::Quiescent {
            return Err(UncommittedBoundary);
        }
        let (rdram, byte_len) = with_host(|host| (host.runtime_rdram, host.runtime_rdram_len));
        let physical_len = fn64_runtime::rdram::DEFAULT_RDRAM_SIZE;
        if rdram.is_null() {
            return Err(NoRdram);
        }
        if byte_len < physical_len {
            return Err(IncompleteRdram { byte_len });
        }

        if crate::task_dispatch::HLE_RENDER_CONTINUATION.with_borrow(Option::is_some) {
            return Err(RendererInFlight);
        }
        let batch_handed_off = crate::task_dispatch::async_lle_render_pending();
        with_host(|host| {
            let fabric = &mut host.device_fabric;
            if fabric.snapshot().now.get() != executor.sim_time {
                return Err(UncommittedBoundary);
            }
            // A pending submission also owns rollback counters and an early DMA
            // completion latch which the public fabric snapshot cannot represent.
            //
            // Exact interleaving: a batch handed to the renderer worker is
            // the exception. The worker holds no guest borrow; its RDRAM
            // writes and DPC state are published on this thread when the batch
            // joins, at an instant fixed by guest time. Until then guest state
            // is the same however far the worker has run, so peers compare the
            // batch's command range here and its pixels at the first poll after
            // it retires. The field exists only then; every other digest keeps
            // its encoding.
            let submission = fabric.pending_dpc_submission();
            let retirement = fabric.outstanding_dpc_retirement();
            match (batch_handed_off, submission, retirement) {
                (false, None, None) => {}
                (true, Some(submission), Some(_)) => state.field(&submission),
                _ => return Err(RendererInFlight),
            }
            if matches!(
                host.rsp_interpreter_state,
                RspInterpreterStateEvidenceSnapshot::InFlight { .. }
            ) {
                // Every suspended RSP phase (paced slice, counted wait, or
                // polling wait) commits its RDRAM, DMEM, IMEM, DPC submissions,
                // and device registers before yielding to the CPU, so peers can
                // compare it deterministically. The fields exist only then;
                // every other digest (including Paced/Counted tags 0 and 1)
                // keeps its encoding. An unquiesced in-flight phase
                // without a suspended snapshot still fails loudly with
                // `RspInFlight`.
                crate::task_dispatch::with_suspended_rsp(|resume_at, wait, steps, machine| {
                    state.field(&resume_at);
                    state.field(&wait);
                    state.field(&steps);
                    state.field(machine);
                })
                .ok_or(RspInFlight)?;
            }
            state.field(&fabric.evidence_snapshot());
            state.field(&fabric.stalled_dpc());
            state.field(&fabric.pending_dpc_retirements().collect::<Vec<_>>());
            // The release snapshot omits this latch. It decides whether PI
            // completion copies bytes into guest memory or only posts a message.
            state.field(
                &host
                    .pending_pi_completions
                    .iter()
                    .map(|pending| {
                        // `owner` is bound by the conditional field below.
                        let PendingPiCompletion {
                            request: _,
                            rdram: _,
                            rdram_len: _,
                            owner: _,
                            bytes_committed,
                        } = pending;
                        *bytes_committed
                    })
                    .collect::<Vec<_>>(),
            );
            // A raw owner posts OS_EVENT_PI, which the release wire cannot tell
            // apart from a managed null retQueue. A raw MMIO start is already
            // distinguished above (its bytes commit at the deadline), so only a
            // pending osEPiRawStartDma transfer needs the extra field. Emitting
            // it only then keeps every other state's digest byte-identical to
            // the pre-owner encoding, so earlier recorder checkpoints still
            // verify.
            let raw_precommitted: Vec<u64> = host
                .pending_pi_completions
                .iter()
                .enumerate()
                .filter(|(_, pending)| {
                    pending.bytes_committed
                        && matches!(pending.owner, crate::PendingPiCompletionOwner::RawOsEvent)
                })
                .map(|(index, _)| u64::try_from(index).expect("pending PI index fits u64"))
                .collect();
            if !raw_precommitted.is_empty() {
                state.field(&raw_precommitted);
            }
            Ok(())
        })?;
        state.field(&executor);
        state.field(&host_evidence_snapshot());
        state.field(&crate::system::current_fpc_csr());
        // The field exists only under a policy that charges for drawing work;
        // every other digest keeps its encoding.
        if let Some(drawing) = crate::task_dispatch::rdp_work::charged_drawing_state() {
            state.field(&drawing.registers());
        }
        // The fields exist only when simulation-mutating memory rules are active;
        // every rule-free or disabled run keeps the exact byte-identical encoding.
        if let Some(rules_digest) = crate::memory_rules::active_simulation_rules_digest() {
            state.field(&rules_digest);
            state.field(&crate::memory_rules::fired_write_once_sequence_numbers());
        }
        // Complete 340-byte extension checkpoint exists ONLY when a WASM
        // extension is armed; unarmed runs keep the exact byte-identical digest.
        if let Some(ext_checkpoint) = crate::extension::capture_checkpoint_bytes_if_armed() {
            state.field(&ext_checkpoint);
        }
        // The next fetch can stall on a tag, and `CACHE` Index Load Tag reads it.
        #[cfg(feature = "recomp-rs")]
        state.field(&fn64_cpu_runtime::cpi::icache_tags());
        #[cfg(feature = "recomp-rs")]
        state.field(&fn64_cpu_runtime::cpi::dcache_tags());
        // Under issue timing the next word can stall on the last one, too. The
        // fields exist only there.
        #[cfg(feature = "recomp-rs")]
        if fn64_cpu_runtime::cpi::issue_timing() {
            state.field(&fn64_cpu_runtime::cpi::predecessor());
            // Peers can stop inside a step. The field exists only then.
            #[cfg(feature = "dynamic-mapped-runtime")]
            if let Some(step) = crate::save_state::open_step() {
                let crate::save_state::OpenStep { pc, ran, slot } = step;
                state.field(&pc);
                state.field(&ran);
                state.field(&slot.map(|slot| slot.pc));
                state.field(&slot.map(|slot| slot.target));
                state.field(&slot.map(|slot| slot.annulled));
            }
        }
        // A dirty line has what RDRAM does not. The fields exist only for a
        // session with exact caches.
        #[cfg(feature = "recomp-rs")]
        if let Some(caches) = fn64_cpu_runtime::primary_cache::snapshot() {
            let fn64_cpu_runtime::primary_cache::PrimaryCacheSnapshot {
                data_tags,
                data_words,
                code_words,
            } = caches;
            state.field(&data_tags);
            state.field(&data_words);
            state.field(&code_words);
            state.field(&crate::ai::MMIO.with_borrow(|mmio| mmio.mi.mode));
        }

        let mut sha = Sha256::new();
        hash_field(&mut sha, b"fn64-sim-state-digest-v11");
        hash_field(&mut sha, &state.0);
        sha.update(wire_len(physical_len));
        // Hash the full 8 MiB physical RDRAM in one zero-copy pass with
        // XXH3-128 (~0.15-0.25 ms vs ~3.15 ms for full-RDRAM SHA-256), then
        // fold the 128-bit digest into the outer SHA-256. Every fn64 host is
        // compile-time little-endian, so raw backing-storage order is canonical
        // and every 1-bit RDRAM perturbation still changes the digest at the
        // exact same poll.
        let rdram_xxh3 = with_registered_physical_rdram_read(|rdram| {
            rdram.with_storage_bytes(xxhash_rust::xxh3::xxh3_128)
        })
        .ok_or(NoRdram)?;
        sha.update(rdram_xxh3.to_le_bytes());
        Ok(SimulationStateDigest::from_bytes(sha.finalize().into()))
    }

    fn wire_len(len: usize) -> [u8; 8] {
        u64::try_from(len)
            .expect("simulation digest field length exceeds u64")
            .to_le_bytes()
    }

    fn hash_field(sha: &mut Sha256, bytes: &[u8]) {
        sha.update(wire_len(bytes.len()));
        sha.update(bytes);
    }

    /// The v1 projection uses little-endian scalars, explicit enum tags and an
    /// eight-byte length prefix on each field. Snapshot owners sort unordered
    /// collections by guest identity and retain semantically ordered queues.
    #[derive(Default)]
    struct Encoding(Vec<u8>);

    impl Encoding {
        fn field(&mut self, value: &impl Encode) {
            let offset = self.0.len();
            self.0.extend_from_slice(&[0; 8]);
            value.encode(self);
            let len = wire_len(self.0.len() - offset - 8);
            self.0[offset..offset + 8].copy_from_slice(&len);
        }
    }

    trait Encode {
        fn encode(&self, out: &mut Encoding);

        fn encode_slice(values: &[Self], out: &mut Encoding)
        where
            Self: Sized,
        {
            for value in values {
                out.field(value);
            }
        }
    }

    macro_rules! integer {
    ($($ty:ty),+ $(,)?) => {$(
        impl Encode for $ty {
            fn encode(&self, out: &mut Encoding) {
                out.0.extend_from_slice(&self.to_le_bytes());
            }
        }
    )+};
}
    integer!(i8, i16, i32, i64, u16, u32, u64);

    impl Encode for u8 {
        fn encode(&self, out: &mut Encoding) {
            out.0.push(*self);
        }
        fn encode_slice(values: &[Self], out: &mut Encoding) {
            out.0.extend_from_slice(values);
        }
    }

    impl Encode for bool {
        fn encode(&self, out: &mut Encoding) {
            u8::from(*self).encode(out);
        }
    }

    impl<T: Encode> Encode for &T {
        fn encode(&self, out: &mut Encoding) {
            (*self).encode(out);
        }
    }

    impl<T: Encode, const N: usize> Encode for [T; N] {
        fn encode(&self, out: &mut Encoding) {
            T::encode_slice(self, out);
        }
    }

    impl<T: Encode> Encode for Vec<T> {
        fn encode(&self, out: &mut Encoding) {
            T::encode_slice(self, out);
        }
    }

    impl<T: Encode> Encode for Option<T> {
        fn encode(&self, out: &mut Encoding) {
            match self {
                None => out.field(&0u8),
                Some(value) => {
                    out.field(&1u8);
                    out.field(value);
                }
            }
        }
    }

    impl<A: Encode, B: Encode> Encode for (A, B) {
        fn encode(&self, out: &mut Encoding) {
            out.field(&self.0);
            out.field(&self.1);
        }
    }

    macro_rules! scalar {
        ($ty:ty, $get:ident) => {
            impl Encode for $ty {
                fn encode(&self, out: &mut Encoding) {
                    self.$get().encode(out);
                }
            }
        };
    }
    scalar!(RdramAddr, offset);
    scalar!(RspMemAddr, get);
    scalar!(EmulatedInstant, get);
    scalar!(Cycles, get);
    scalar!(AiDmaId, get);
    scalar!(SavedRcpInterruptMask, bits);
    scalar!(ControllerPollOrdinal, get);
    scalar!(ControllerReadOrdinal, get);
    scalar!(ControllerPortSet, bits);

    // Destructure every snapshot so a field added by an owner requires an
    // explicit decision here. Exclusions are named at the point of encoding.
    macro_rules! structure {
    ($name:ident { $($field:ident),+ $(,)? } $(ignore { $($ignored:ident),+ $(,)? })?) => {
        impl Encode for $name {
            fn encode(&self, out: &mut Encoding) {
                let Self { $($field),+ $(, $($ignored: _),+)? } = self;
                $(out.field($field);)+
            }
        }
    };
}

    macro_rules! variants {
    ($name:ident { $($tag:literal => $variant:ident $(($arg:ident))? $({$($field:ident),+})?),+ $(,)? }) => {
        impl Encode for $name {
            fn encode(&self, out: &mut Encoding) {
                match self {
                    $(Self::$variant $(($arg))? $({$($field),+})? => {
                        out.field(&($tag as u8));
                        $(out.field($arg);)?
                        $($(out.field($field);)+)?
                    })+
                }
            }
        }
    };
}

    structure!(CommittedControllerPoll {
        ordinal,
        at,
        bundle,
        ports_read,
        port_read_ordinals
    });
    structure!(ContInput {
        button,
        stick_x,
        stick_y
    });

    // External getter-only type from `fn64-runtime::multiplayer`; fields are
    // session, poll_ordinal, active port set, and the four-port input array.
    impl Encode for InputBundle {
        fn encode(&self, out: &mut Encoding) {
            out.field(self.session().as_bytes());
            out.field(&self.poll_ordinal());
            out.field(&self.ports());
            out.field(&ControllerPort::ALL.map(|port| self.input(port)));
        }
    }

    structure!(ExecutorControlEvidenceSnapshot {
        kernel_authority,
        rdram,
        threads,
        run_queue,
        pending_resumes,
        stopped_waits,
        // Extends the v1 control-state projection alongside `stopped_waits`
        // (same-commit digest comparisons include orphaned queue waiters).
        orphaned_waits,
        queues,
        timers,
        event_table,
        running,
        continuing,
        continuing_masked,
        host_kernel_work,
        sim_time,
        os_time_bias,
        cp0_count,
        cp0_count_phase,
        cp0_compare,
        cp0_timer_pending,
    });
    structure!(StoppedWaitEvidenceSnapshot { thread, wait });
    variants!(StoppedWaitKindEvidenceSnapshot {
        0 => Recv { queue_addr },
        1 => Send { queue_addr, msg, placement },
        2 => CompletedResume(resume)
    });
    variants!(KernelAuthorityEvidenceSnapshot { 0 => HostKernel, 1 => GuestKernel });
    variants!(RdramRegistrationEvidenceSnapshot { 0 => Absent, 1 => LegacyUnbounded, 2 => Present {len} });
    structure!(ThreadEvidenceSnapshot {
        id,
        priority,
        state,
        started,
        rcp_interrupt_mask
    });
    variants!(ThreadState { 0 => Stopped, 1 => Runnable, 2 => Running, 3 => BlockedOnRecv, 4 => BlockedOnSend, 5 => Dead });
    variants!(ThreadRcpInterruptMaskEvidenceSnapshot { 0 => Live(mask), 1 => Retired });
    structure!(PendingResumeEvidenceSnapshot { thread, resume });
    variants!(Resume { 0 => Start, 1 => Continue, 2 => Delivered(message), 3 => SendUnblocked, 4 => WouldBlock });
    structure!(ExecutorQueueEvidenceSnapshot { address, queue });
    structure!(MesgQueueEvidenceSnapshot {
        capacity,
        first,
        messages,
        blocked_receivers,
        blocked_senders
    });
    structure!(BlockedReceiverEvidenceSnapshot { id, priority });
    structure!(BlockedSenderEvidenceSnapshot {
        id,
        priority,
        msg,
        placement
    });
    variants!(SendPlacement { 0 => Tail, 1 => Head });
    structure!(TimerWheelEvidenceSnapshot {
        next_id,
        firing_order
    });
    structure!(TimerEvidenceSnapshot {
        id,
        deadline,
        interval,
        queue_addr,
        msg,
        armed_by
    });
    structure!(EventRegistrationEvidenceSnapshot {
        event,
        queue_addr,
        msg
    });
    variants!(ExecutorRunningEvidenceSnapshot { 0 => Quiescent, 1 => Active(thread) });
    structure!(HostKernelWorkEvidenceSnapshot {
        profile,
        service_class,
        occurrence,
        interrupted_thread,
        accepted_at,
        deadline
    });
    variants!(HostKernelAdapterProfile { 0 => N64RecompLibultraV1 });
    variants!(HostKernelServiceClass { 0 => DirectPifSi });

    structure!(DeviceSnapshot {
        now,
        pi_dram_addr,
        pi_cart_addr,
        pi_status,
        ai_status,
        ai_length,
        ai_dram_addr,
        ai_control,
        ai_dacrate,
        ai_bitrate,
        si_dram_addr,
        si_status,
        vi_current,
        vi_intr,
        vi_v_sync,
        tv_type,
        vi_field_interval,
        sp_busy,
        sp_status,
        sp_mem_addr,
        sp_dram_addr,
        sp_imem_generation,
        dp_busy,
        dpc_start,
        dpc_end,
        dpc_current,
        dpc_status,
        dpc_clock,
        dpc_busy,
        dpc_pipe_busy,
        dpc_tmem_busy,
        pending_dpc,
        mi_pending,
        mi_mask,
        pi_domain1,
        pi_domain2,
    });
    use fn64_runtime::device::DiagnosticRegisters;
    structure!(DiagnosticRegisters {
        ibist, tbist, span_test, span_addr, spans, line_addr, lines
    });
    structure!(DeviceEvidenceSnapshot {
        guest,
        pi_timing_policy,
        pi_buffer,
        cart_write,
        pi_bus_latch,
        diagnostics,
        si_word_addr,
        si_word_data,
        pending_pi,
        current_ai,
        queued_ai,
        ai_dma_address_carry,
        pending_dpc,
        pending_si,
        si_dma_error,
        si_latency,
        pif_control_latency,
        mi_interrupt_occurrences,
        pif_ram,
        joybus_frame_configured,
        rsp_dmem,
        rsp_imem,
        sp_dma_readback,
        sp_pc,
        sp_semaphore,
        active_sp_dma,
        queued_sp_dma,
        sp_dma_setup_cycles,
        vi_registers,
        vi_epoch,
        pending_vi_token,
        pending_sp_token,
        sp_yield_response,
        sp_full_sync_token,
        pending_dp_token,
        scheduled_events,
        next_event_sequence,
        next_ai_dma_id,
        save_bytes,
        pending_eeprom_write,
    });
    variants!(TvType { 0 => Pal, 1 => Ntsc, 2 => Mpal });
    structure!(PiDomainTiming {
        latency,
        pulse_width,
        page_size,
        release
    });
    use fn64_runtime::device::PiCartWrite;
    structure!(PiCartWrite { word, expires_at });
    structure!(PendingPiSnapshot {
        token,
        request,
        blocks
    });
    use fn64_runtime::device::PiBlockProgress;
    structure!(PiBlockProgress {
        started_at,
        completes_at,
        timing,
        landed
    });
    structure!(PiDmaRequest {
        direction,
        dram_addr,
        device,
        len
    });
    variants!(DmaDirection { 0 => ToRdram, 1 => FromRdram });
    variants!(PiDeviceAddress {
        0 => RomOffset(offset),
        1 => SramOffset(offset),
        2 => Dom1Addr3Offset(offset)
    });
    structure!(PendingAiSnapshot {
        paused_remaining,
        id,
        token,
        request,
        started_at,
        deadline
    });
    structure!(QueuedAiSnapshot { id, request });
    structure!(AiDmaRequest {
        dram_addr,
        len,
        sample_rate_hz
    });
    structure!(PendingDpcSnapshot {
        submission,
        rollback_start,
        rollback_end,
        rollback_current,
        rollback_status,
        tail_flushed
    });
    structure!(DpcSubmission {
        token,
        source,
        start,
        end
    });
    variants!(DpcSubmissionSource { 0 => Rdram, 1 => Dmem });
    variants!(PendingSiSnapshot {
        0 => Dma {token, request, staged_write},
        1 => PifControl {token, command},
    });
    structure!(SiDmaRequest { kind, dram_addr });
    variants!(SiDmaKind { 0 => DramToPif, 1 => PifToDram, 2 => ControllerQuery, 3 => ControllerRead });
    variants!(PifControlCommand { 0 => TerminateBoot, 1 => WordWrite });
    structure!(InterruptOccurrence {
        source,
        at,
        event_sequence
    });
    variants!(InterruptSource { 0 => Sp, 1 => Si, 2 => Ai, 3 => Vi, 4 => Pi, 5 => Dp });
    structure!(PendingSpDmaSnapshot { token, request });
    structure!(SpDmaReadback {
        mem_addr,
        dram_addr,
        length,
    });
    structure!(SpDmaRequest {
        direction,
        mem_addr,
        dram_addr,
        encoded_len
    });
    variants!(SpYieldResponse { 0 => RunsToCompletion, 1 => FinishEarly { delay_cycles } });
    variants!(SpDmaDirection { 0 => RdramToRsp, 1 => RspToRdram });
    structure!(ScheduledDeviceEventSnapshot {
        at,
        sequence,
        token,
        kind
    });
    variants!(ScheduledDeviceEventKind {
        0 => Pi, 1 => Ai, 2 => Si, 3 => PifControl, 4 => SpDma, 5 => Vi, 6 => Sp, 7 => Dp, 8 => DpcRetire, 9 => SpSignal(command), 10 => DpcPublish, 11 => RawBreak,
    });
    structure!(PendingEepromWriteSnapshot {
        offset,
        data,
        ready_at
    });

    use fn64_runtime::device::StalledDpc;
    structure!(StalledDpc {
        source,
        command_start,
        exposed_end,
        bytes_required,
        retained_words
    });
    // External getter-only type from `fn64-runtime::device`; fields are token,
    // deadline, completion kind, and redeemed flag.
    impl Encode for PendingDpcRetirement {
        fn encode(&self, out: &mut Encoding) {
            out.field(&self.token());
            out.field(&self.deadline());
            out.field(&self.completion());
            out.field(&self.redeemed());
        }
    }
    variants!(DpcRetirementCompletion { 0 => FullSync, 1 => NoInterrupt });

    structure!(AbiHostEvidenceSnapshot {
        runtime_peripherals,
        controller_manager,
        flash,
        rdram_regs,
        sections,
        rsp_boot_images,
        loaded_rsp_task,
        rsp_task_lineages,
        next_rsp_task_admission_generation,
        rsp_interpreter_state,
        audio_task_execution,
        rom_installed,
        installed_rom,
        cartridge_save,
        cart_rom_handle_vram,
        flash_handle_vram,
        leo_disk,
        thread_handles,
        thread_guest_ids,
        guest_running_thread_global,
        timer_handles,
        next_synthetic_thread_id,
        registered_rdram,
        debug_hardware,
        ai_next_buffer_bug_flag,
    });
    structure!(RuntimePeripheralEvidenceSnapshot {
        peripherals,
        pending_pi_completions,
        pending_si_completion,
        pending_host_interrupt_routes,
        completed_pfs_is_plug,
        vi,
    });
    structure!(PeripheralsEvidenceSnapshot {
        vi,
        retrace,
        pif,
        controller_paks,
        transfer_paks,
        voice_units
    });
    // The authoritative gate supplies every pad sample while the digest is usable.
    impl Encode for PifEvidenceSnapshot {
        fn encode(&self, out: &mut Encoding) {
            let Self {
                ports,
                inputs: _,
                rumble_on,
                rumble_unlocked,
                accessory_links: _,
            } = self;
            out.field(ports);
            out.field(rumble_on);
            out.field(rumble_unlocked);
            if let Some(links) = self.swapped_accessory_links() {
                out.field(links);
            }
        }
    }
    variants!(AccessoryLink {
        0 => Wired, 1 => Removed { insert, since }, 2 => Unidentified,
        3 => Identified { motor_ready },
    });
    variants!(SwapAccessory { 0 => ControllerPak, 1 => RumblePak });
    variants!(PortState {
        0 => StandardControllerNoPak, 1 => StandardControllerControllerPak,
        2 => StandardControllerRumblePak, 3 => StandardControllerTransferPak,
        4 => VoiceRecognitionUnit, 5 => Absent,
    });
    structure!(ControllerPakEvidenceSnapshot {
        bank_count,
        active_bank,
        notes,
        raw
    });
    structure!(PfsNoteEvidenceSnapshot { key, pages });
    structure!(PfsKey {
        company_code,
        game_code,
        game_name,
        ext_name
    });
    structure!(TransferPakEvidenceSnapshot {
        now,
        enabled,
        transfer_bank,
        access_mode,
        cartridge,
        cartridge_pulled,
        reset_detected,
    });
    structure!(GameBoyCartridgeEvidenceSnapshot { rom, ram, mapper });
    variants!(GameBoyMapperEvidenceSnapshot {
        0 => RomOnly,
        1 => Mbc1 {ram_enabled, rom_low5, upper2, ram_mode},
        2 => Mbc2 {ram_enabled, rom_bank},
        3 => Mbc3 {timer_present, ram_enabled, rom_bank, select, latch_armed, rtc, latched_rtc, subsecond_cycles},
        4 => Mbc5 {ram_enabled, rom_bank, ram_bank, rumble_variant},
    });
    use fn64_runtime::voice::VoiceEvidenceSnapshot;
    structure!(VoiceEvidenceSnapshot {
        initialized,
        raw_init_step,
        expected_words,
        words,
        mask,
        analog_gain,
        digital_gain,
        status,
        pending_result,
    });
    structure!(VoiceData {
        warning,
        answer_num,
        voice_level,
        voice_sn,
        voice_time,
        answer,
        distance
    });
    structure!(ViEvidenceSnapshot {
        mode_ptr,
        next_mode_ptr,
        next_mode_resets_overrides,
        special_features,
        next_special_features,
        x_scale_bits,
        y_scale_bits,
        next_x_scale_bits,
        next_y_scale_bits,
        blanked,
        next_blanked,
        fade,
        next_fade,
        repeat_line,
        next_repeat_line,
        current_framebuffer,
        next_framebuffer,
        swap_count,
        retrace_target,
        retrace_count,
        retrace_phase,
    });
    variants!(PendingViFade { 0 => Unchanged, 1 => Disabled, 2 => Factor(factor) });
    structure!(RetraceScheduleEvidenceSnapshot { interval, next_due });
    structure!(PendingPiCompletionEvidenceSnapshot {
        request,
        rdram_len,
        ret_queue,
        ret_mesg
    });
    structure!(PendingSiCompletionEvidenceSnapshot { request, owner });
    variants!(PendingSiCompletionOwnerEvidenceSnapshot {
        0 => ProcessRdram {rdram_len},
        1 => OsEvent,
        2 => PfsIsPlug(transaction),
    });
    structure!(PfsIsPlugTransactionEvidenceSnapshot {
        thread,
        queue,
        message,
        result_addr,
        bitpattern
    });
    structure!(PendingHostInterruptRouteEvidenceSnapshot { occurrence });
    structure!(PendingViModeEvidenceSnapshot { registers, fields });
    structure!(AbiViEvidenceSnapshot {
        pending_mode,
        active_mode,
        pending_control,
        pending_x_scale_bits,
        pending_y_scale_bits,
        active_x_scale_bits,
        active_y_scale_bits,
    });
    structure!(ControllerManagerEvidenceSnapshot {
        initialized,
        channels
    });
    structure!(FlashEvidenceSnapshot {
        write_buffer,
        erase_complete,
        status,
        identity,
        initialized,
        pending,
        mode,
        erase_setup
    });
    variants!(FlashMode {
        0 => ReadArray,
        1 => Status,
        2 => SiliconId,
        3 => LoadBytePage
    });
    variants!(FlashEraseSetup {
        0 => None,
        1 => Chip,
        2 => Sector(sector)
    });
    structure!(RdramChipRegisterFileEvidenceSnapshot { chips });
    structure!(RdramChipEvidenceSnapshot {
        device_type,
        device_id_reg,
        device_id,
        delay,
        mode,
        refresh_interval,
        refresh_row,
        ras_interval,
        min_interval,
        address_select,
        device_manufacturer,
        row
    });
    structure!(FlashIdentity {
        flash_type,
        flash_maker
    });
    structure!(PendingFlashOperation {
        operation,
        ready_at
    });

    impl Encode for FlashOperation {
        fn encode(&self, out: &mut Encoding) {
            // These usize values are offsets and lengths in the cartridge save.
            match *self {
                Self::Erase { offset, len } => {
                    out.field(&0u8);
                    out.field(&u64::try_from(offset).expect("Flash offset exceeds u64"));
                    out.field(&u64::try_from(len).expect("Flash erase length exceeds u64"));
                }
                Self::Program { offset } => {
                    out.field(&1u8);
                    out.field(&u64::try_from(offset).expect("Flash offset exceeds u64"));
                }
            }
        }
    }

    use fn64_runtime::overlay::FuncEntryEvidenceSnapshot;
    impl Encode for SectionRegistryEvidenceSnapshot {
        fn encode(&self, out: &mut Encoding) {
            let Self {
                sections,
                loaded_sections,
                runtime_loads,
                static_mirror,
                static_storage_ends,
            } = self;
            out.field(sections);
            let loaded: Vec<_> = loaded_sections
                .iter()
                .map(|&section| u64::try_from(section).expect("section index exceeds u64"))
                .collect();
            out.field(&loaded);
            out.field(runtime_loads);
            out.field(static_mirror);
            out.field(static_storage_ends);
        }
    }
    structure!(SectionEvidenceSnapshot {
        rom_addr,
        ram_addr,
        size,
        funcs
    });
    structure!(FuncEntryEvidenceSnapshot { offset, rom_size });

    impl Encode for SectionLoadEvidenceSnapshot {
        fn encode(&self, out: &mut Encoding) {
            let Self { section, load_vram } = self;
            out.field(&u64::try_from(*section).expect("section index exceeds u64"));
            out.field(load_vram);
        }
    }

    impl Encode for StaticMirrorEvidenceSnapshot {
        fn encode(&self, out: &mut Encoding) {
            let Self {
                section,
                next_rom,
                next_static_off,
            } = self;
            out.field(&u64::try_from(*section).expect("section index exceeds u64"));
            out.field(next_rom);
            out.field(next_static_off);
        }
    }

    impl Encode for StaticStorageEndEvidenceSnapshot {
        fn encode(&self, out: &mut Encoding) {
            let Self { section, end } = self;
            out.field(&u64::try_from(*section).expect("section index exceeds u64"));
            out.field(end);
        }
    }

    structure!(RspBootImageEvidenceSnapshot {
        rdram_offset,
        bytes
    });
    structure!(LoadedRspTaskEvidenceSnapshot {
        task_offset,
        admission_generation,
        header,
        resumed_data_identity
    });
    structure!(RspTaskDataIdentityEvidenceSnapshot {
        rdram_offset,
        byte_len,
        sha256
    });
    structure!(RspTaskLineageEvidenceSnapshot {
        task_offset,
        admission_generation,
        original_header,
        data_identity,
        phase
    });
    variants!(RspTaskLineagePhaseEvidenceSnapshot { 0 => Running, 1 => ResumeAuthorized, 2 => ResumeLoaded });
    structure!(OsTaskHeader {
        task_type,
        flags,
        ucode_boot,
        ucode_boot_size,
        ucode,
        ucode_size,
        ucode_data,
        ucode_data_size,
        dram_stack,
        dram_stack_size,
        output_buff,
        output_buff_size,
        data_ptr,
        data_size,
        yield_data_ptr,
        yield_data_size,
    });
    variants!(RspInterpreterStateEvidenceSnapshot {
        0 => Reset, 1 => Exact(state), 2 => HleCompatibility(state),
        3 => HleCompatibilityUnavailable {owner}, 4 => InFlight {owner},
    });
    variants!(RspInterpreterOwner {
        0 => Task {offset, admission_generation}, 1 => RawKick {admission_generation},
    });
    scalar!(task_dispatch::RspTaskAdmissionGeneration, get);
    variants!(AudioTaskExecutionPolicy {
        0 => Unconfigured, 1 => Translated {artifact_sha256}, 2 => LleAccuracy, 3 => DiagnosticSkip,
    });
    structure!(InstalledRomEvidenceSnapshot { byte_len, sha256 });
    variants!(CartridgeSaveEvidenceSnapshot { 0 => Unidentified, 1 => NoCartridgeSave, 2 => Configured(save_type) });
    variants!(CartridgeSaveType { 0 => Eeprom4k, 1 => Eeprom16k, 2 => SramBanked, 3 => FlashRam });
    structure!(LeoDiskConfig {
        handle_vram,
        latency,
        page_size,
        release,
        pulse_width
    });
    structure!(ThreadHandleEvidenceSnapshot {
        osthread_offset,
        executor_thread_id
    });
    structure!(ThreadGuestIdEvidenceSnapshot {
        executor_thread_id,
        guest_os_id
    });
    structure!(TimerHandleEvidenceSnapshot {
        ostimer_offset,
        timer_id
    });
    structure!(RegisteredRdramEvidenceSnapshot { present, byte_len });
    variants!(DebugHardware { 0 => None, 1 => Msp, 2 => Kmc, 3 => Isv });

    use crate::task_dispatch::SuspendedRspWait;
    use fn64_audio::rsp::interpreter::RspPoll;
    use fn64_audio::rsp::runtime::{RspArchitecturalState, RspDpCommandSource, RspDpSubmission};

    variants!(SuspendedRspWait { 0 => Paced, 1 => Counted(at), 2 => Poll(poll) });
    variants!(RspPoll { 0 => Signal, 1 => ReadDma, 2 => FrozenDpc });

    // External getter-only type from `fn64-audio::rsp::runtime`. Intentionally
    // excludes host-internal replay bookkeeping (`rdram_read_epoch`,
    // `rdram_before_images`, `rdram_storage_identity`), which has no public
    // getter and is documented in `docs/NETPLAY.md`.
    impl Encode for RspArchitecturalState {
        fn encode(&self, out: &mut Encoding) {
            out.field(self.gprs());
            out.field(&self.dma_dram_address());
            out.field(&self.dma_mem_address());
            out.field(&self.dma_current_dram_address());
            out.field(&self.dma_current_mem_address());
            out.field(&self.dma_current_length());
            out.field(&self.jump_target());
            out.field(&self.resume_address());
            out.field(&self.resume_delay());
            let vu = self.vu();
            out.field(&vu.regs.r);
            out.field(&std::array::from_fn::<_, 8, _>(|lane| vu.acc.signed(lane)));
            out.field(&vu.flags.vco);
            out.field(&vu.flags.vcc);
            out.field(&vu.flags.vce);
            out.field(&vu.div_in);
            out.field(&vu.div_in_loaded);
            out.field(&vu.div_out);
            out.field(&self.sp_status());
            out.field(&self.sp_semaphore());
            out.field(&self.dma_read_length());
            out.field(&self.dma_write_length());
            out.field(&self.dp_start());
            out.field(&self.dp_end());
            out.field(&self.dp_current());
            out.field(&self.dp_status());
            out.field(&self.dp_clock());
            out.field(&self.dp_busy());
            out.field(&self.dp_pipe_busy());
            out.field(&self.dp_tmem_busy());
            out.field(&self.dp_submissions());
        }
    }

    impl Encode for RspDpSubmission {
        fn encode(&self, out: &mut Encoding) {
            out.field(&self.start);
            out.field(&self.end);
            out.field(self.source());
            out.field(&self.read_epoch().get());
        }
    }
    variants!(RspDpCommandSource { 0 => RdramWords(words), 1 => XbusBytes(bytes) });

    impl<T: Encode> Encode for &[T] {
        fn encode(&self, out: &mut Encoding) {
            T::encode_slice(self, out);
        }
    }
}

#[cfg(all(test, feature = "dynamic-mapped-runtime"))]
mod mapped_global_pending_tests {
    use super::*;

    #[test]
    fn mapped_running_thread_global_pending_is_thread_local() {
        note_mapped_running_thread_global_pending(false);
        assert!(!mapped_running_thread_global_pending());
        note_mapped_running_thread_global_pending(true);
        assert!(mapped_running_thread_global_pending());

        let other_thread_saw = std::thread::spawn(mapped_running_thread_global_pending)
            .join()
            .expect("spawned thread");
        assert!(
            !other_thread_saw,
            "pending flag must be thread-local and must not leak across threads"
        );

        note_mapped_running_thread_global_pending(false);
        assert!(!mapped_running_thread_global_pending());
    }
}
