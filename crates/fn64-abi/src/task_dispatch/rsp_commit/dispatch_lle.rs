use super::*;
use crate::task_dispatch::rdp_cost_shadow::{self, Source};
use crate::task_dispatch::rdp_work::TaskWork;

thread_local! {
    /// Per-thread bounded cache of pre-decoded 4 KiB RSP IMEM images, eliminating
    /// per-chunk `Vec<u32>` allocations and redundant `predecode_imem` passes
    /// across LLE task chunks and repeated graphics/audio tasks.
    static IMEM_PROGRAM_CACHE: std::cell::RefCell<fn64_audio::rsp::ImemProgramCache> =
        std::cell::RefCell::new(fn64_audio::rsp::ImemProgramCache::new());
}

fn cached_imem_program(
    imem: &[u8; fn64_runtime::RSP_MEMORY_BANK_SIZE],
    imem_generation: u64,
) -> (std::sync::Arc<fn64_audio::rsp::CachedImemProgram>, u64) {
    IMEM_PROGRAM_CACHE.with(|cache| {
        let (program, status) = cache
            .borrow_mut()
            .get_or_compile_with_generation(imem, imem_generation);
        let rebuilt_words = match status {
            fn64_audio::rsp::ImemCacheLookup::Hit => 0,
            fn64_audio::rsp::ImemCacheLookup::Miss => program.word_count() as u64,
        };
        (program, rebuilt_words)
    })
}

/// Coherence hook installed on `RspMachine` whenever deferred GPU-resident
/// ranges are active: lazily flushes overlapping GPU surfaces into `rdram`
/// BEFORE SP DMA reads, and flushes+invalidates BEFORE SP DMA writes so
/// partial RSP writes preserve untouched GPU pixels and never strand stale GPU
/// buffers.
pub(crate) struct GpuResidentRspCoherenceHook;

impl fn64_audio::rsp::runtime::RspRdramCoherenceHook for GpuResidentRspCoherenceHook {
    fn before_dma(
        &mut self,
        access: fn64_audio::rsp::runtime::RspDmaAccessKind,
        span: fn64_audio::rsp::runtime::RspRdramDmaSpan,
        rdram: &mut [u8],
    ) {
        let start = u32::try_from(span.start())
            .expect("RSP DMA RDRAM span start exceeds physical 32-bit range");
        let end = u32::try_from(span.end())
            .expect("RSP DMA RDRAM span end exceeds physical 32-bit range");
        let range = fn64_render::ir::PhysicalRange::try_new(start, end)
            .expect("validated nonzero RSP DMA RDRAM span must form a valid PhysicalRange");
        match access {
            fn64_audio::rsp::runtime::RspDmaAccessKind::ReadFromRdram => {
                let _ = sync_gpu_resident_range_if_overlapping(rdram, range);
            }
            fn64_audio::rsp::runtime::RspDmaAccessKind::WriteToRdram => {
                sync_and_invalidate_gpu_resident_range_on_slice(rdram, range);
            }
        }
    }
}

#[allow(dead_code)]
mod checkpoints;
mod polling;
mod prefix;

#[cfg(test)]
thread_local! {
    pub(crate) static AFTER_PREFIX: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
}
use fn64_audio::rsp::{
    interpreter::{RspCheckpointStop, RspSliceWait},
    rsp_cycles_to_master,
    runtime::{RspDpCommandSource, RspDpSubmission},
};
use polling::{CountedWait, PollingTask, RspWait};
pub(crate) use polling::{
    abandon_lle_poll, cancel_lle_poll_on_cpu_halt, has_due_rsp_wait_at_or_before,
    lle_poll_pending, lle_poll_wait_kind_name, rsp_wait_deadline, take_poll_observation,
    try_advance_due_rsp_waits, try_advance_lle_poll, wake_rsp_poll_on_cpu_write,
    with_suspended_rsp, SuspendedRspWait,
};
#[cfg(test)]
pub(crate) use polling::{advance_lle_poll, set_lle_poll_steps};
#[cfg(feature = "recomp-rs")]
pub(crate) use polling::{load_lle_poll, save_lle_poll, SavedPollingTask};

enum Segment {
    Atomic,
    Start(u64),
    Resume(Box<PollingTask>),
}

/// Run the persistent RSP state from its admitted PC through BREAK, resolving
/// every IMEM overlay generation and forwarding DPC work to the renderer.
/// This is the universal clean-room path for custom/unknown task types.
pub(crate) unsafe fn dispatch_lle_task(
    rdram: *mut u8,
    // `None` is a raw `SP_STATUS` clear-halt kick: the RSP was started directly
    // through MMIO with no `OSTask` behind it.
    task_addr: Option<RdramAddr>,
    recognize_graphics_microcode: bool,
    machine_state: Option<fn64_audio::rsp::runtime::RspMachineState>,
    microcode_data: Option<TaskMicrocodeDataIdentity>,
    authoritative_family: Option<fn64_render::UcodeId>,
    guest_task_observation: Option<crate::render_observation::PendingGuestTaskObservation>,
) -> LleTaskResult {
    let result = unsafe {
        run_segment(
            rdram,
            task_addr,
            recognize_graphics_microcode,
            machine_state,
            microcode_data,
            authoritative_family,
            guest_task_observation,
            Segment::Atomic,
        )
    };
    match result {
        Ok(Some(res)) => res,
        // host-invariant: Segment::Atomic never suspends to PollingTask
        Ok(None) => panic!("atomic RSP dispatch cannot suspend"),
        Err(report) => {
            let _ = crate::guest_crash::park_or_return_fault(report.clone());
            crate::guest_crash::panic_on_crash(Err(report))
        }
    }
}

pub(crate) unsafe fn start_pollable_lle(
    rdram: *mut u8,
    loader_cycles: u64,
    task_addr: Option<RdramAddr>,
    machine_state: Option<fn64_audio::rsp::runtime::RspMachineState>,
    microcode_data: Option<TaskMicrocodeDataIdentity>,
    authoritative_family: Option<fn64_render::UcodeId>,
    guest_task_observation: Option<crate::render_observation::PendingGuestTaskObservation>,
) -> Option<LleTaskResult> {
    match unsafe {
        run_segment(
            rdram,
            task_addr,
            task_addr.is_some(),
            machine_state,
            microcode_data,
            authoritative_family,
            guest_task_observation,
            Segment::Start(loader_cycles),
        )
    } {
        Ok(res) => res,
        Err(report) => {
            let _ = crate::guest_crash::park_or_return_fault(report.clone());
            crate::guest_crash::panic_on_crash(Err(report))
        }
    }
}

/// A host pacing limit can fall between END writes of the same RDP command.
/// Walk the captured bytes once, including across same-source ring wraps.
/// The normal assembler still owns validation and all submission metadata.
#[derive(Default)]
struct DpcSliceBoundary {
    inspected: usize,
    /// Bytes to the next opcode, relative to the next fetch.
    remaining: usize,
    xbus: bool,
}

impl DpcSliceBoundary {
    fn inside_command(&mut self, submissions: &[RspDpSubmission]) -> bool {
        for fetch in &submissions[self.inspected..] {
            if self.remaining != 0 && self.xbus != fetch.is_xbus() {
                // The assembler must reject a switch within a command.
                return false;
            }
            self.xbus = fetch.is_xbus();
            let len = (fetch.end - fetch.start) as usize;
            while self.remaining < len {
                let opcode = match fetch.source() {
                    RspDpCommandSource::RdramWords(words) => {
                        (words[self.remaining / 4] >> 24) as u8
                    }
                    RspDpCommandSource::XbusBytes(bytes) => bytes[self.remaining],
                };
                self.remaining +=
                    fn64_render::ir::DramCommandStream::command_width(opcode) as usize;
            }
            self.remaining -= len;
        }
        self.inspected = submissions.len();
        self.remaining != 0
    }
}

#[test]
fn paced_rsp_cut_matches_the_structural_scan_at_every_fetch() {
    for opcode in 0..=u8::MAX {
        let width = fn64_render::raw_rdp_command_width(opcode).unwrap();
        let mut words = vec![0x2400_0000; width as usize / 4];
        words[0] = u32::from(opcode) << 24;
        let mut boundary = DpcSliceBoundary::default();
        let mut fetches = Vec::new();
        for (index, pair) in words.chunks_exact(2).enumerate() {
            let start = (index as u32 * 8) % 32;
            fetches.push(RspDpSubmission::from_rdram_words(
                start,
                start + 8,
                pair.to_vec(),
            ));
            let prefix = &words[..(index + 1) * 2];
            let scan = fn64_render::inspect_raw_rdp_structural_workload(prefix).unwrap();
            assert_eq!(boundary.inside_command(&fetches), scan.is_incomplete());
        }
    }
}

unsafe fn run_segment(
    rdram: *mut u8,
    // `None` is a raw `SP_STATUS` clear-halt kick: the RSP was started directly
    // through MMIO with no `OSTask` behind it.
    task_addr: Option<RdramAddr>,
    recognize_graphics_microcode: bool,
    machine_state: Option<fn64_audio::rsp::runtime::RspMachineState>,
    microcode_data: Option<TaskMicrocodeDataIdentity>,
    authoritative_family: Option<fn64_render::UcodeId>,
    mut guest_task_observation: Option<crate::render_observation::PendingGuestTaskObservation>,
    segment: Segment,
) -> Result<Option<LleTaskResult>, crate::GuestCrashReport> {
    const CHUNK_STEPS: u64 = 1 << 20;
    const MAX_TASK_STEPS: u64 = 1 << 26;
    /// How far a paced audio task may read RDRAM ahead of the master clock.
    /// A title can kick its synthesis task while the last sample transfers of
    /// that frame are still on, or queued for, the PI bus: the RSP reaches
    /// each voice after its transfer lands. Running the whole task at the
    /// kick mixes the ring's previous contents instead. One slice is roughly
    /// 0.1 ms; see "RSP progress against PI transfers" in
    /// docs/HARDWARE-AMBIGUITY.md for the measured margin.
    const PACED_SLICE_STEPS: u64 = 1 << 12;
    /// A polling loop that nothing wakes looks again after this many steps.
    const POLL_RETRY_STEPS: u64 = 1 << 16;

    // The HLE renderer records its own preflight boundary. Graphics LLE then
    // bypasses that boundary and forwards raw DPC work directly, so record the
    // whole recognized LLE phase here and retain a separate breakdown from
    // the aggregate graphics-phase total.
    let gfx_started =
        (recognize_graphics_microcode && time_pump_stages()).then(std::time::Instant::now);
    // NON-graphics LLE -- in the WM2000 block lane that is the audio ucode,
    // which runs under `AudioTaskExecutionPolicy::LleAccuracy` and therefore
    // never reaches `dispatch_audio_task` (the only site that feeds
    // `AUDIO_DISPATCH_NS`). Untimed, its cost silently joined "executor self"
    // and read as runtime overhead. Time it here so the phase split accounts
    // for every task the RSP interpreter runs, not just the graphics ones.
    let non_gfx_started =
        (!recognize_graphics_microcode && time_pump_stages()).then(std::time::Instant::now);
    let join_time = || RENDER_JOIN_WAIT_NS.get() + RENDER_JOIN_WAIT_RDP_DEADLINE_NS.get();
    let before_segment = gfx_started
        .or(non_gfx_started)
        .map(|_| (join_time(), NATIVE_IMAGE_NS.get()));
    let mut rsp_execution_ns = 0u64;
    let mut raw_rdp_ns = 0u64;

    #[cfg(feature = "field-costs")]
    fn64_runtime::field_costs::begin_segment();
    let (
        mut dmem,
        mut cached_program,
        mut pending_rebuilt_words,
        mut pc,
        imem_generation,
        rdram_len,
        static_aliases,
    ) = with_host(|host| {
        let fabric = &host.device_fabric;
        let gen = fabric.rsp_memory().imem_generation();
        let (program, rebuilt) = cached_imem_program(
            fabric.rsp_memory().bank(fn64_runtime::RspMemoryBank::Imem),
            gen,
        );
        (
            *fabric.rsp_memory().bank(fn64_runtime::RspMemoryBank::Dmem),
            program,
            rebuilt,
            fabric.sp_pc(),
            gen,
            host.runtime_rdram_len,
            host.sections.loaded_static_storage_ranges(),
        )
    });
    assert!(
        !rdram.is_null() && rdram_len != 0,
        "RSP LLE task has no registered process RDRAM allocation"
    );
    let owner = match &segment {
        Segment::Resume(pending) => pending.owner,
        _ => match task_addr {
            Some(task_addr) => task_interpreter_owner(task_addr),
            None => acquire_raw_kick_interpreter_owner(),
        },
    };
    let pollable = !matches!(segment, Segment::Atomic);
    // Read before the run, as `dispatch_raw_rsp_start` does: the program may
    // overwrite its own task header, also before it suspends in a poll.
    let audio_task = match &segment {
        Segment::Resume(pending) => pending.audio_task,
        _ => fn64_runtime::OsTaskHeader::from_dmem(&dmem).task_type == M_AUDTASK,
    };
    let raw_kick = pollable && task_addr.is_none();
    let paced = raw_kick && audio_task;
    let finish_segment = |suspended, steps: u64, interpreter_ns, rdp_ns| {
        #[cfg(feature = "field-costs")]
        fn64_runtime::field_costs::finish_segment(audio_task, paced, suspended, steps);
        let (Some(start), Some((before, image_before))) =
            (gfx_started.or(non_gfx_started), before_segment)
        else {
            return;
        };
        // A dependency can join the previous DPC batch inside either exit.
        // The join already has its own charge, including inside an executor step.
        let joins = join_time().saturating_sub(before);
        let elapsed = (start.elapsed().as_nanos() as u64).saturating_sub(joins);
        let kind = if paced {
            SegmentKind::PacedAudio
        } else if audio_task {
            SegmentKind::OtherAudio
        } else {
            SegmentKind::NonAudio
        };
        let image_ns = NATIVE_IMAGE_NS.get().saturating_sub(image_before);
        note_rsp_segment(kind, suspended, elapsed, interpreter_ns, steps, image_ns);
        // Preserve the census's graphics/non-graphics split and count a
        // completed task only once, even when its time spans several pumps.
        if recognize_graphics_microcode {
            GFX_NS.set(GFX_NS.get() + elapsed);
            GFX_LLE_NS.set(GFX_LLE_NS.get() + elapsed);
            GFX_LLE_RSP_NS.set(GFX_LLE_RSP_NS.get() + interpreter_ns);
            GFX_LLE_RDP_NS.set(GFX_LLE_RDP_NS.get() + rdp_ns);
            if !suspended {
                GFX_CALLS.set(GFX_CALLS.get() + 1);
                GFX_LLE_CALLS.set(GFX_LLE_CALLS.get() + 1);
            }
        } else {
            AUDIO_LLE_NS.set(AUDIO_LLE_NS.get() + elapsed);
            AUDIO_LLE_RSP_NS.set(AUDIO_LLE_RSP_NS.get() + interpreter_ns);
            if !suspended {
                AUDIO_LLE_CALLS.set(AUDIO_LLE_CALLS.get() + 1);
            }
        }
    };
    let first_slice = matches!(segment, Segment::Start(_));
    let resumed_paced = matches!(&segment, Segment::Resume(task) if task.wait == RspWait::Paced);
    let loader_cycles = match &segment {
        Segment::Start(cycles) => *cycles,
        _ => 0,
    };
    let (slice_origin, counted) = match &segment {
        Segment::Resume(pending) => match pending.wait {
            RspWait::Paced => (pending.next_poll, false),
            RspWait::Counted(wait) => (wait.at, true),
            RspWait::Poll(_) => (polling::now(), false),
        },
        _ => (polling::now(), false),
    };
    if fn64_runtime::rcp_trace::active() {
        fn64_runtime::rcp_trace::record(fn64_runtime::rcp_trace::Event::Segment {
            resume: matches!(segment, Segment::Resume(_)),
            audio: audio_task,
            pc,
            imem_generation,
            origin: slice_origin,
        });
    }
    let mut initial_imem: Option<[u8; fn64_runtime::RSP_MEMORY_BANK_SIZE]> = None;
    let mut initial_generation = imem_generation;
    let mut initial_recognized_family = None;
    let mut prior_steps = 0;
    let mut replacements = Vec::new();
    let mut imem_override: Option<[u8; fn64_runtime::RSP_MEMORY_BANK_SIZE]> = None;
    unsafe { trace_rsp_rdram_words(rdram, rdram_len) };
    let (dma_ranges, _) = rsp_dma_storage_layout(rdram_len, static_aliases);
    #[cfg(feature = "recomp-rs")]
    let catalog_writer = crate::recompiled::begin_catalog_nested_writer(
        unsafe { std::slice::from_raw_parts(rdram, rdram_len) },
        "RSP LLE execution",
    );
    // Execute directly against the live allocation. RSP stores are bounded by
    // the admitted DMA ranges and logged by the machine for post-run JIT
    // invalidation; no full-allocation snapshot or memcmp is needed.
    let rdram_slice = unsafe { std::slice::from_raw_parts_mut(rdram, rdram_len) };
    let mut machine = fn64_audio::rsp::runtime::RspMachine::new(rdram_slice);
    machine.set_loader_cycles(loader_cycles);
    machine.set_dma_rdram_ranges(dma_ranges);
    if has_gpu_resident_ranges() {
        machine.set_rdram_coherence_hook(Box::new(GpuResidentRspCoherenceHook));
    }
    machine.load_dmem_logical(&dmem);
    if let Segment::Resume(pending) = segment {
        initial_imem = Some(pending.initial_imem);
        initial_generation = pending.initial_generation;
        initial_recognized_family = pending.initial_recognized_family;
        prior_steps = pending.steps;
        replacements = pending.replacements;
        continue_rsp_interpreter_phase(owner, &mut machine, pending.state);
        machine.ctx.steps = prior_steps;
        // CPU CLR_FREEZE may have drained the range after suspension.
        // Restoring stale CURRENT here would reissue it or poll forever.
        // For all other poll types, synchronize fabric-owned DPC transaction
        // status bits so an async render retirement that happened during
        // suspension cannot be resurrected on resume.
        // A paced task suspended between two arbitrary instructions, and the
        // CPU and RDP kept running: every device register is the fabric's.
        if matches!(
            pending.wait,
            RspWait::Paced
                | RspWait::Counted(_)
                | RspWait::Poll(fn64_audio::rsp::interpreter::RspPoll::FrozenDpc)
        ) {
            let fabric = with_host(|host| host.device_fabric.rsp_execution_state());
            machine.overlay_device_execution_state(fabric);
        } else {
            let live_dpc_status = with_host(|host| host.device_fabric.snapshot().dpc_status);
            machine.sync_dpc_transaction_status(live_dpc_status);
        }
        machine.set_sp_status_raw(crate::pi::live_sp_status());
    } else if let Some(state) = machine_state {
        continue_rsp_interpreter_phase(owner, &mut machine, state);
    } else {
        begin_rsp_interpreter_phase(owner, &mut machine);
    }
    let rendering = raw_kick && async_lle_render_pending();
    if raw_kick {
        machine.capture_signal_writes();
    }
    let mut total_steps = prior_steps;
    let mut total_rsp_cycles = 0u64;
    let mut overlays = 0u64;
    let debug_dir =
        crate::diag_env::diag_env("FN64_RSP_LLE_DEBUG_DIR").map(std::path::PathBuf::from);
    const DEBUG_TAIL_STEPS: u64 = 1 << 16;
    const DEBUG_PC_RING: usize = 4096;
    let debug_initial = debug_dir
        .as_ref()
        .map(|_| (dmem, *cached_program.raw_bytes(), pc));
    let mut debug_pc_ring = std::collections::VecDeque::with_capacity(DEBUG_PC_RING);
    trace_rsp_dmem_words(&machine.dmem_logical(), overlays, pc);
    let mut wait = None;
    let mut use_checkpoints = raw_kick && !paced && cached_program.has_status_checkpoints();
    let mut stop = RspStop::Break;
    let mut boundary = DpcSliceBoundary::default();
    let mut extension_start = None;
    let mut prefix = prefix::Stream::default();
    loop {
        let bound_steps = if resumed_paced {
            total_steps - prior_steps
        } else {
            total_steps
        };
        let chunk = if extension_start.is_some() {
            1
        } else if debug_dir.is_some() {
            let tail_start = MAX_TASK_STEPS - DEBUG_TAIL_STEPS;
            if bound_steps >= tail_start {
                1
            } else {
                CHUNK_STEPS.min(tail_start - bound_steps)
            }
        } else {
            CHUNK_STEPS
        };
        #[cfg(feature = "field-costs")]
        let execute = fn64_runtime::field_costs::sound(fn64_runtime::field_costs::Sound::Execute);
        let rsp_started = time_pump_stages().then(std::time::Instant::now);
        let single_step =
            raw_kick && machine.sp_status() & fn64_runtime::SP_STATUS_SINGLE_STEP != 0;
        let mut at_slice_limit = false;
        let (result, poll) = if single_step {
            (
                fn64_audio::rsp::run_cached_imem(&cached_program, pc, &mut machine, 1),
                None,
            )
        } else if paced {
            let result = fn64_audio::rsp::run_cached_imem(
                &cached_program,
                pc,
                &mut machine,
                PACED_SLICE_STEPS.saturating_sub(total_steps - prior_steps).max(1),
            );
            let spent = total_steps - prior_steps + result.steps >= PACED_SLICE_STEPS;
            (result, spent.then_some(RspWait::Paced))
        } else if use_checkpoints {
            let ran = total_steps - prior_steps;
            let slice = chunk.min(POLL_RETRY_STEPS.saturating_sub(ran).max(1));
            let (result, stop_kind) =
                cached_program.run_checkpointed_slice(pc, &mut machine, slice, ran);
            at_slice_limit = matches!(stop_kind, RspCheckpointStop::Budget);
            let wait = match stop_kind {
                RspCheckpointStop::Poll(poll) => RspWait::Poll(poll),
                RspCheckpointStop::Checkpoint | RspCheckpointStop::Budget => RspWait::Paced,
            };
            (result, Some(wait))
        } else if raw_kick {
            let ran = total_steps - prior_steps;
            let slice = chunk.min(POLL_RETRY_STEPS);
            let (result, wait) = cached_program.run_watched_slice(pc, &mut machine, slice, ran);
            let wait = wait.map(|wait| match wait {
                RspSliceWait::Poll(poll) => RspWait::Poll(poll),
                RspSliceWait::Counted(wait) => {
                    let ran = rsp_cycles_to_master(total_rsp_cycles + result.rsp_cycles);
                    RspWait::Counted(CountedWait { wait, at: slice_origin.saturating_add(ran) })
                }
            });
            // A live renderer can clear END_VALID or advance CURRENT only
            // after we give the device clock a turn. Keep the same SP owner
            // and cumulative step bound, even for an endless busy loop.
            at_slice_limit = result.steps == slice;
            let wait =
                wait.or_else(|| (rendering || extension_start.is_some()).then_some(RspWait::Paced));
            (result, wait)
        } else if pollable {
            let (result, poll) =
                cached_program.run_pollable_slice(pc, &mut machine, chunk.min(POLL_RETRY_STEPS));
            (result, poll.map(RspWait::Poll))
        } else {
            (
                fn64_audio::rsp::run_cached_imem(&cached_program, pc, &mut machine, chunk),
                None,
            )
        };
        if let Some(started) = rsp_started {
            rsp_execution_ns = rsp_execution_ns.saturating_add(started.elapsed().as_nanos() as u64);
        }
        #[cfg(feature = "field-costs")]
        drop(execute);
        crate::dpc_copy_census::note_rsp_chunk(
            recognize_graphics_microcode,
            result.steps,
            std::mem::take(&mut pending_rebuilt_words),
        );
        total_steps = total_steps
            .checked_add(result.steps)
            .expect("RSP task step counter overflow");
        total_rsp_cycles = total_rsp_cycles.saturating_add(result.rsp_cycles);
        if debug_dir.is_some() && chunk == 1 {
            if debug_pc_ring.len() == DEBUG_PC_RING {
                debug_pc_ring.pop_front();
            }
            debug_pc_ring.push_back(result.pc);
        }
        let bound_steps = if resumed_paced {
            total_steps - prior_steps
        } else {
            total_steps
        };
        if bound_steps > MAX_TASK_STEPS {
            if let (Some(dir), Some((initial_dmem, initial_imem, initial_pc))) =
                (debug_dir.as_ref(), debug_initial.as_ref())
            {
                let live_imem = imem_override
                    .as_ref()
                    .unwrap_or_else(|| cached_program.raw_bytes());
                dump_lle_debug_state(
                    dir,
                    initial_dmem,
                    initial_imem,
                    *initial_pc,
                    live_imem,
                    &machine,
                    result.pc,
                    total_steps,
                    overlays,
                    &debug_pc_ring,
                );
            }
            panic!(
                "RSP task exceeded deterministic {MAX_TASK_STEPS}-instruction admission bound at PC {:#06x}",
                result.pc
            );
        }
        pc = result.pc;
        match result.reason {
            fn64_audio::rsp::RspExitReason::Broke => break,
            fn64_audio::rsp::RspExitReason::Halted => {
                stop = RspStop::SelfHalt;
                break;
            }
            fn64_audio::rsp::RspExitReason::ImemDmaWrite => {
                let live_imem = imem_override
                    .as_ref()
                    .unwrap_or_else(|| cached_program.raw_bytes());
                machine.complete_imem_dma_write(live_imem);
            }
            fn64_audio::rsp::RspExitReason::SwapOverlay => {
                if initial_imem.is_none() {
                    initial_imem = Some(*cached_program.raw_bytes());
                }
                let imem_buf = imem_override.get_or_insert_with(|| *cached_program.raw_bytes());
                machine.complete_imem_dma(imem_buf);
                overlays = overlays
                    .checked_add(1)
                    .expect("RSP IMEM overlay generation counter overflow");
                let next_gen = imem_generation
                    .checked_add(overlays)
                    .expect("RSP IMEM generation evidence overflow");
                let (next_program, rebuilt_words) = cached_imem_program(imem_buf, next_gen);
                cached_program = next_program;
                use_checkpoints = raw_kick && !paced && cached_program.has_status_checkpoints();
                pending_rebuilt_words = pending_rebuilt_words.saturating_add(rebuilt_words);
                replacements.push(PendingImemReplacement {
                    generation: next_gen,
                    image: *imem_buf,
                    recognized_family: None,
                });
                trace_rsp_dmem_words(&machine.dmem_logical(), overlays, pc);
            }
            fn64_audio::rsp::RspExitReason::StepLimit => {
                // Only move a synthetic graphics slice limit. A live
                // SP_STATUS checkpoint, a proven wait and BREAK still stop
                // the interpreter. Bound the extension by one retry interval.
                if poll == Some(RspWait::Paced)
                    && at_slice_limit
                    && boundary.inside_command(machine.pending_dp_submissions())
                    && extension_start.is_none_or(|start| total_steps - start < POLL_RETRY_STEPS)
                {
                    extension_start.get_or_insert(total_steps);
                    continue;
                }
                if poll.is_some() {
                    wait = poll;
                    break;
                }
                if raw_kick && !paced && !use_checkpoints && !single_step && debug_dir.is_none() {
                    prefix.offer(&mut machine);
                }
            }
            reason => {
                if let (Some(dir), Some((initial_dmem, initial_imem, initial_pc))) =
                    (debug_dir.as_ref(), debug_initial.as_ref())
                {
                    let live_imem = imem_override
                        .as_ref()
                        .unwrap_or_else(|| cached_program.raw_bytes());
                    dump_lle_debug_state(
                        dir,
                        initial_dmem,
                        initial_imem,
                        *initial_pc,
                        live_imem,
                        &machine,
                        result.pc,
                        total_steps,
                        overlays,
                        &debug_pc_ring,
                    );
                }
                panic!(
                    "RSP LLE task stopped at PC {:#06x} after {total_steps} instructions: {reason:?}",
                    result.pc
                )
            }
        }
        if single_step {
            stop = RspStop::SelfHalt;
            break;
        }
    }

    #[cfg(feature = "field-costs")]
    let commit = fn64_runtime::field_costs::sound(fn64_runtime::field_costs::Sound::Commit);
    if raw_kick && wait.is_none() && matches!(stop, RspStop::Break) {
        prefix.at_break(&machine);
    }
    dmem = machine.dmem_logical();
    // Retained polls commit at suspension and overlay live CPU state at
    // resume. An uninterrupted raw kick, a paced slice and what runs up to or
    // from a counted wait have one issue-time origin each.
    let signals_queued = match wait {
        Some(RspWait::Poll(_)) => false,
        Some(RspWait::Paced | RspWait::Counted(_)) => true,
        None => resumed_paced || counted || (first_slice && raw_kick),
    };
    let signal_writes = if signals_queued {
        machine.take_signal_writes()
    } else {
        Vec::new()
    };
    // The microcode ran past any later request, so it cannot answer one itself.
    // A paced slice and what follows a wait still see live status when they resume.
    let sampled_sp_status = machine.take_sampled_sp_status();
    let yield_response = if raw_kick && first_slice && !paced && sampled_sp_status {
        fn64_runtime::SpYieldResponse::FinishEarly {
            delay_cycles: fn64_runtime::Cycles::new(rsp_cycles_to_master(PACED_SLICE_STEPS)),
        }
    } else {
        fn64_runtime::SpYieldResponse::RunsToCompletion
    };
    let sp_interrupt_effect = machine.take_sp_interrupt_effect();
    let dp_start_written = machine.take_dp_start_written();
    let dp_start_written_after_last_fetch = machine.take_dp_start_written_after_last_fetch();
    let mut deferred_dpc_history = machine.take_deferred_dpc_history();
    let raw_dp_submission_count = deferred_dpc_history.submissions().len();
    let dp_submissions = deferred_dpc_history.take_submissions();
    // Snapshot AFTER draining deferred_dpc_history so a suspended polling
    // snapshot never retains uncommitted DPC submissions or before-images.
    let mut saved = wait.map(|wait| (wait, machine.snapshot_state()));
    let final_architectural_state = machine.snapshot_architectural_state();
    if fn64_runtime::rcp_trace::active() {
        fn64_runtime::rcp_trace::record(fn64_runtime::rcp_trace::Event::SegmentEnd {
            pc,
            suspended: wait.is_some(),
            status: final_architectural_state.sp_status(),
            cycles: total_rsp_cycles,
        });
    }
    let guest_task_outcome =
        if final_architectural_state.sp_status() & fn64_runtime::SP_STATUS_YIELDED == 0 {
            crate::GuestTaskOutcome::Completed
        } else {
            crate::GuestTaskOutcome::Yielded
        };
    let rdram_writes = machine.take_rdram_writes();
    census_unpopulated_sp_dma(&mut machine);
    drop(machine);

    invalidate_rsp_writes(&rdram_writes);
    crate::ai_stages::note_rsp_writes(rdram_slice, &rdram_writes, audio_task);
    commit_rsp_rdram_writes(
        RspWriterCommitSourceV1::Interpreter { owner },
        rdram_slice,
        &rdram_writes,
    );
    #[cfg(feature = "recomp-rs")]
    catalog_writer.commit(unsafe { std::slice::from_raw_parts(rdram, rdram_len) });
    let mut registers =
        rsp_execution_state_from_architectural(&final_architectural_state, pc & 0x0ffc);
    // An RSP slice can touch DPC state after the previous SP completion but
    // before its async DPC retirement -- either by submitting new DPC work or
    // by mutating DPC registers (such as `DP_END <= CURRENT` or `DP_STATUS`).
    // Join the prior async transaction before committing mutated DPC registers.
    // An independent audio kick that leaves DPC registers untouched still runs
    // without waiting on the renderer.
    let dpc_mutated = raw_dp_submission_count != 0
        || with_host(|host| {
            rsp_dpc_registers_differ(&registers, &host.device_fabric.rsp_execution_state())
        });
    if dpc_mutated && async_lle_render_pending() {
        join_async_lle_render_task(crate::RenderBatchJoinCause::LaterGraphics);
        let post_join_status = with_host(|host| host.device_fabric.snapshot().dpc_status);
        sync_post_join_dpc_transaction_status(&mut registers, post_join_status);
        if let Some((_, state)) = saved.as_mut() {
            state.sync_dpc_transaction_status(post_join_status);
        }
    }
    if !signal_writes.is_empty() {
        // The terminal register image would publish late sets before an
        // intervening CPU clear. Only queued commands own the signal bits.
        use fn64_runtime::device::SP_STATUS_SIGNALS;
        registers.sp_status = (registers.sp_status & !SP_STATUS_SIGNALS)
            | (crate::pi::live_sp_status() & SP_STATUS_SIGNALS);
    }
    let trailing_dpc_mutated = dp_submissions.last().is_some_and(|last| {
        const TRAILING_MODE_BITS: u32 = fn64_runtime::DPC_STATUS_XBUS_DMEM_DMA
            | fn64_runtime::DPC_STATUS_FREEZE
            | fn64_runtime::DPC_STATUS_FLUSH;
        let expected_mode = if last.is_xbus() {
            fn64_runtime::DPC_STATUS_XBUS_DMEM_DMA
        } else {
            0
        };
        registers.dpc_current != last.end
            || registers.dpc_end != last.end
            || (registers.dpc_status & TRAILING_MODE_BITS) != expected_mode
            || (dp_start_written_after_last_fetch && registers.dpc_start != last.start)
    });
    // Every captured submission in `dp_submissions` was fetched while FREEZE
    // and FLUSH were clear. Keep those trailing bits out of the pre-settle
    // fabric commit so settling the earlier in-slice submissions cannot drop
    // them; `reapply_trailing_rsp_dpc_state` restores the final trailing DPC
    // registers immediately after settlement.
    let mut pre_settle_registers = registers;
    if raw_dp_submission_count != 0 && trailing_dpc_mutated {
        pre_settle_registers.dpc_status &=
            !(fn64_runtime::DPC_STATUS_FREEZE | fn64_runtime::DPC_STATUS_FLUSH);
    }
    let live_imem = imem_override
        .as_ref()
        .unwrap_or_else(|| cached_program.raw_bytes());
    commit_rsp_memory_state(
        &dmem,
        live_imem,
        overlays,
        pre_settle_registers,
        dp_start_written,
    );
    if !signals_queued {
        apply_rsp_sp_interrupt_effect(sp_interrupt_effect);
    }
    let committed_generation = with_host(|host| host.device_fabric.rsp_memory().imem_generation());
    assert_eq!(
        committed_generation,
        imem_generation
            .checked_add(overlays)
            .expect("RSP IMEM generation evidence overflow"),
        "RSP transactional IMEM replacement count diverged from the committed fabric generation"
    );

    if let Some((wait, mut state)) = saved {
        if raw_dp_submission_count != 0 {
            // Resolve backend-owned graphics microcode recognition BEFORE
            // settling DPC work can hand the backend off to the worker thread,
            // so a resumed poll hitting BREAK without touching DPC never
            // borrows a worker-owned backend or pulls its retirement early.
            let initial_imem_ref = initial_imem
                .as_ref()
                .unwrap_or_else(|| cached_program.raw_bytes());
            resolve_graphics_microcode_recognitions(
                task_addr,
                recognize_graphics_microcode,
                microcode_data,
                authoritative_family,
                initial_imem_ref,
                &mut initial_recognized_family,
                &mut replacements,
            );
            // Settle DPC work already issued before entering the poll exactly
            // once here, so neither a later resume nor a CPU SP_SET_HALT can
            // drop, duplicate, or trip uncommitted-submission assertions.
            let mut suspended_observation = None;
            let settled = unsafe {
                settle_rsp_dp_submissions(
                    rdram,
                    task_addr,
                    raw_dp_submission_count,
                    dp_submissions,
                    &deferred_dpc_history,
                    &mut suspended_observation,
                    guest_task_outcome,
                    gfx_started,
                    &mut raw_rdp_ns,
                )
            }?;
            if let Some(mut pending) = settled.pending_raw_dpc_task_batch {
                let mut dpc = settled.dpc_observations;
                dpc.append(&mut pending.observations);
                pending.observations = dpc;
                schedule_raw_dpc_task_batch(pending, total_rsp_cycles.max(1));
                if trailing_dpc_mutated {
                    // Interleaving closed: a trailing DPC register mutation
                    // (such as `DP_START = next; DP_END = next` after an
                    // earlier submission in the same slice) cannot coexist with
                    // an active `pending_dpc` transaction whose commit asserts
                    // `live.current/end == submission.end`. Join and retire the
                    // earlier batch before restoring the trailing DPC pointers.
                    join_async_lle_render_task(crate::RenderBatchJoinCause::LaterGraphics);
                }
            } else {
                record_rsp_rdp_observations(settled.dpc_observations);
                if settled.dp_full_sync == fn64_render::DpFullSyncStatus::Reached {
                    if let Err(error) = crate::pi::start_live_dp_full_sync() {
                        return Err(crate::guest_crash::raise_or_return_fault(
                            "dispatch_lle",
                            format!("suspended RSP DPC FullSync completion: {error}"),
                        ));
                    }
                }
            }
            if trailing_dpc_mutated {
                reapply_trailing_rsp_dpc_state(registers, dp_start_written_after_last_fetch);
            }
            let live_dpc_status = with_host(|host| host.device_fabric.snapshot().dpc_status);
            state.sync_dpc_transaction_status(live_dpc_status);
        }
        if first_slice {
            crate::pi::begin_live_rcp_task().expect("polling RSP must own an idle SP token");
        }
        crate::pi::publish_live_sp_signals(total_rsp_cycles, &signal_writes)
            .unwrap_or_else(|error| panic!("suspended RSP signals: {error}"));
        let ran_to =
            slice_origin.saturating_add(rsp_cycles_to_master(total_rsp_cycles));
        let next_poll = match wait {
            RspWait::Counted(wait) => {
                wait.ends_at().min(ran_to + rsp_cycles_to_master(POLL_RETRY_STEPS))
            }
            RspWait::Paced | RspWait::Poll(_) => ran_to,
        };
        polling::suspend(Box::new(PollingTask {
            owner,
            audio_task,
            wait,
            state,
            recognize_graphics_microcode,
            initial_recognized_family,
            data: microcode_data,
            family: authoritative_family,
            observation: guest_task_observation,
            steps: total_steps,
            initial_imem: initial_imem.unwrap_or_else(|| *cached_program.raw_bytes()),
            initial_generation,
            replacements,
            next_poll,
        }));
        #[cfg(feature = "field-costs")]
        drop(commit);
        finish_segment(
            true,
            total_steps - prior_steps,
            rsp_execution_ns,
            raw_rdp_ns,
        );
        return Ok(None);
    }

    let mut observations = Vec::new();
    // Resolve backend-owned recognition before any raw-DPC task batch can
    // move that backend to the worker. The observations remain unpublished
    // until the batch completes, so their guest-visible order is unchanged.
    // LOUD: `fn64.rsp-rdp-observations.v2` types `MicrocodeRecognition` and
    // `ImemReplacementCommitted`'s `task_address` as a non-optional u32 under
    // `deny_unknown_fields`, so a raw SP kick's overlays are NOT REPRESENTED in
    // that stream. Emitting nothing is deliberate: any placeholder address would
    // be indistinguishable from a real task at that offset. Representing them
    // needs a v3 wire and a schema bump. DPC observations carry no task address
    // and are emitted for both owners.
    if let Some(task_addr) = task_addr {
        let initial_imem_ref = initial_imem
            .as_ref()
            .unwrap_or_else(|| cached_program.raw_bytes());
        resolve_graphics_microcode_recognitions(
            Some(task_addr),
            recognize_graphics_microcode,
            microcode_data,
            authoritative_family,
            initial_imem_ref,
            &mut initial_recognized_family,
            &mut replacements,
        );
        let recognition_data = recognize_graphics_microcode.then(|| {
            microcode_data.unwrap_or_else(|| {
                panic!(
                    "RSP graphics task {:#010x} has no task-start microcode-data identity",
                    task_addr.offset()
                )
            })
        });
        if let Some(data) = recognition_data {
            observations.push(RspRdpObservationKind::MicrocodeRecognition {
                task_addr,
                imem_generation: initial_generation,
                text_sha256: imem_sha256(initial_imem_ref),
                data_addr: data.addr,
                data_size: data.size,
                data_sha256: data.sha256,
                family: initial_recognized_family
                    .expect("initial graphics microcode recognition must be resolved"),
            });
        }
        for replacement in replacements {
            // One 4 KiB IMEM digest serves both observations. They described
            // the same `replacement.image` and nothing mutates it between
            // them, so the two hashes were always equal; computing it once
            // makes that identity structural rather than coincidental.
            let text_sha256 = imem_sha256(&replacement.image);
            observations.push(RspRdpObservationKind::ImemReplacementCommitted {
                task_addr,
                imem_generation: replacement.generation,
                text_sha256,
            });
            if let Some(data) = recognition_data {
                observations.push(RspRdpObservationKind::MicrocodeRecognition {
                    task_addr,
                    imem_generation: replacement.generation,
                    text_sha256,
                    data_addr: data.addr,
                    data_size: data.size,
                    data_sha256: data.sha256,
                    family: replacement
                        .recognized_family
                        .expect("replacement graphics microcode recognition must be resolved"),
                });
            }
        }
    } else {
        assert!(
            !recognize_graphics_microcode && microcode_data.is_none(),
            "a raw SP kick has no OSTask and cannot carry microcode-data identity"
        );
    }

    let settled = unsafe {
        settle_rsp_dp_submissions(
            rdram,
            task_addr,
            raw_dp_submission_count,
            dp_submissions,
            &deferred_dpc_history,
            &mut guest_task_observation,
            guest_task_outcome,
            gfx_started,
            &mut raw_rdp_ns,
        )
    }?;
    let dp_full_sync = settled.dp_full_sync;
    let dpc_observations = settled.dpc_observations;
    let mut pending_raw_dpc_task_batch = settled.pending_raw_dpc_task_batch;
    let completed_guest_task_observation = settled.completed_guest_task_observation;

    observations.extend(dpc_observations);
    if let Some(pending) = pending_raw_dpc_task_batch.as_mut() {
        let mut dpc = core::mem::take(&mut pending.observations);
        observations.append(&mut dpc);
        pending.observations = observations;
    } else {
        record_rsp_rdp_observations(observations);
    }
    if trailing_dpc_mutated {
        if let Some(pending) = pending_raw_dpc_task_batch.take() {
            schedule_raw_dpc_task_batch(pending, total_rsp_cycles.max(1));
            join_async_lle_render_task(crate::RenderBatchJoinCause::LaterGraphics);
        }
        reapply_trailing_rsp_dpc_state(registers, dp_start_written_after_last_fetch);
    }
    commit_rsp_interpreter_phase(owner, final_architectural_state);

    if let Some(observation) = completed_guest_task_observation {
        crate::render_observation::record_completed_guest_task(observation);
    }

    if let Some(observation) = guest_task_observation.take() {
        let rdp_execution = if observation.kind() == crate::GuestTaskKind::Audio {
            crate::GuestTaskRdpExecution::NotApplicable
        } else {
            crate::GuestTaskRdpExecution::Unavailable
        };
        crate::render_observation::record_completed_guest_task(observation.complete(
            guest_task_outcome,
            crate::emulated_now(),
            crate::GuestRspDispatchLane::Interpreted,
            rdp_execution,
            crate::GuestTaskQueueIdentity::NotApplicable,
            crate::RenderBatchHostThread::Emulation,
            None,
        ));
    }

    #[cfg(feature = "field-costs")]
    drop(commit);
    finish_segment(
        false,
        total_steps - prior_steps,
        rsp_execution_ns,
        raw_rdp_ns,
    );

    Ok(Some(LleTaskResult {
        steps: total_steps.max(1),
        rsp_cycles: total_rsp_cycles.max(1),
        signal_writes,
        yield_response,
        stop,
        dp_full_sync,
        pending_raw_dpc_task_batch,
    }))
}

fn resolve_graphics_microcode_recognitions(
    task_addr: Option<RdramAddr>,
    recognize_graphics_microcode: bool,
    microcode_data: Option<TaskMicrocodeDataIdentity>,
    authoritative_family: Option<fn64_render::UcodeId>,
    initial_imem: &[u8; fn64_runtime::RSP_MEMORY_BANK_SIZE],
    initial_recognized_family: &mut Option<Option<fn64_render::UcodeId>>,
    replacements: &mut [PendingImemReplacement],
) {
    let Some(task_addr) = task_addr else {
        return;
    };
    if !recognize_graphics_microcode {
        return;
    }
    let data = microcode_data.unwrap_or_else(|| {
        panic!(
            "RSP graphics task {:#010x} has no task-start microcode-data identity",
            task_addr.offset()
        )
    });
    let needs_backend = initial_recognized_family.is_none()
        || replacements.iter().any(|r| r.recognized_family.is_none());
    if needs_backend && async_lle_render_pending() {
        join_async_lle_render_task(crate::RenderBatchJoinCause::LaterGraphics);
    }
    if initial_recognized_family.is_none() {
        *initial_recognized_family =
            Some(identify_microcode_pair(initial_imem, data, authoritative_family));
    }
    for replacement in replacements {
        if replacement.recognized_family.is_none() {
            replacement.recognized_family = Some(identify_microcode_pair(
                &replacement.image,
                data,
                authoritative_family,
            ));
        }
    }
}

fn apply_rsp_sp_interrupt_effect(effect: Option<fn64_audio::rsp::runtime::RspSpInterruptEffect>) {
    if let Some(effect) = effect {
        with_host(|host| match effect {
            fn64_audio::rsp::runtime::RspSpInterruptEffect::Clear => {
                host.device_fabric
                    .clear_interrupt(fn64_runtime::InterruptSource::Sp);
            }
            fn64_audio::rsp::runtime::RspSpInterruptEffect::Set => {
                host.device_fabric
                    .raise_interrupt(fn64_runtime::InterruptSource::Sp);
            }
        });
    }
}

struct SettledRspDpSubmissions {
    dp_full_sync: fn64_render::DpFullSyncStatus,
    dpc_observations: Vec<RspRdpObservationKind>,
    pending_raw_dpc_task_batch: Option<PendingRawDpcTaskBatch>,
    completed_guest_task_observation: Option<crate::GuestTaskObservation>,
}

#[allow(clippy::too_many_arguments)]
unsafe fn settle_rsp_dp_submissions(
    rdram: *mut u8,
    task_addr: Option<RdramAddr>,
    raw_dp_submission_count: usize,
    dp_submissions: Vec<fn64_audio::rsp::runtime::RspDpSubmission>,
    deferred_dpc_history: &fn64_audio::rsp::runtime::RspDeferredDpcHistory,
    guest_task_observation: &mut Option<crate::render_observation::PendingGuestTaskObservation>,
    guest_task_outcome: crate::GuestTaskOutcome,
    gfx_started: Option<std::time::Instant>,
    raw_rdp_ns: &mut u64,
) -> Result<SettledRspDpSubmissions, crate::GuestCrashReport> {
    let coalesced_dp_runs = coalesce_dp_submissions(dp_submissions);
    maybe_report_rsp_dpc_task_shape(task_addr, raw_dp_submission_count, &coalesced_dp_runs);
    let mut dp_full_sync = fn64_render::DpFullSyncStatus::NotReached;
    let mut dpc_observations = Vec::with_capacity(coalesced_dp_runs.len());
    let mut pending_raw_dpc_task_batch = None;
    let mut completed_guest_task_observation = None;
    let trace_limit = rsp_trace_dpc_words_limit();
    // Route ANY non-empty coalesced DP run list (including single-run RDRAM
    // FIFO tasks such as F3DEX / Fast3D titles) through the transactional
    // task-batch path whenever the backend supports it. Previously `len() > 1`
    // forced every 1-run FIFO graphics task onto synchronous `try_dispatch_raw_dpc_via_session`,
    // bypassing `ThreadedRenderBackend` and stalling the emulation thread for
    // the entire RDP rasterization duration.
    // END under FREEZE leaves the range in the fabric. If earlier work
    // was already captured before FREEZE, a batch would activate it at
    // once (#412). Only one such run can use the per-stream latch.
    let dp_frozen = with_host(|host| {
        host.device_fabric.snapshot().dpc_status & fn64_runtime::DPC_STATUS_FREEZE != 0
    });
    assert!(
        !dp_frozen || coalesced_dp_runs.len() <= 1,
        "RSP task completed with {} DP runs while DPC_STATUS.FREEZE is set; the RSP stall this implies on hardware is not modeled",
        coalesced_dp_runs.len()
    );
    let mut task_work = None;
    let task_batch = !coalesced_dp_runs.is_empty()
        && !dp_frozen
        && raw_dpc_task_batch_enabled()
        && RAW_DPC_SESSION.with(|cell| cell.borrow().is_some())
        && RENDER_BACKEND.with(|cell| {
            cell.borrow().as_ref().is_some_and(|backend| {
                backend
                    .backend("raw_dpc_task_batch_capability")
                    .raw_dpc_task_batch_capability()
                    == fn64_render::RawDpcTaskBatchCapability::Transactional
            })
        });
    if !coalesced_dp_runs.is_empty() {
        if let Some(raw_header) = RAW_GFX_PRESENTATION_HEADER.with(|cell| cell.borrow_mut().take())
        {
            if !rdram.is_null() {
                let rdram_slice: &[u8] = unsafe { renderer_rdram_slice(rdram) };
                let task = render_task(&raw_header);
                with_host(|host| {
                    let rsp_memory = host.device_fabric.rsp_memory();
                    RENDER_BACKEND.with(|cell| {
                        if let Some(registered) = cell.borrow_mut().as_mut() {
                            if let Some(backend) = registered.try_backend_mut() {
                                backend.observe_raw_gfx_task(rdram_slice, rsp_memory, &task);
                            }
                        }
                    });
                });
            }
        }
    }
    validate_temporal_guest_read_route(
        deferred_dpc_history.before_image_count(),
        coalesced_dp_runs.len(),
        RAW_DPC_SESSION.with(|cell| cell.borrow().is_some()),
        task_batch,
    );
    if task_batch {
        if let Some(limit) = trace_limit {
            for run in &coalesced_dp_runs {
                let traced = &run.words[..run.words.len().min(limit)];
                eprintln!(
                    "[fn64-rsp-dpc] range [{:#010x}, {:#010x}) xbus={} words={traced:08x?}",
                    run.start, run.end, run.xbus
                );
            }
        }
        let started = gfx_started.map(|_| std::time::Instant::now());
        let dispatch = dispatch_raw_dpc_task_batch_via_session(
            rdram,
            coalesced_dp_runs,
            deferred_dpc_history,
            guest_task_observation
                .take()
                .map(|observation| (observation, guest_task_outcome)),
        )?;
        if let Some(started) = started {
            *raw_rdp_ns = raw_rdp_ns.saturating_add(started.elapsed().as_nanos() as u64);
        }
        match dispatch {
            RawDpcTaskBatchDispatch::Complete(
                full_sync,
                batch_observations,
                render_observation,
                guest_task_observation,
            ) => {
                if let Some(observation) = render_observation {
                    crate::render_observation::record_completed(observation.seal(None));
                }
                dp_full_sync = full_sync;
                dpc_observations.extend(batch_observations);
                completed_guest_task_observation = guest_task_observation;
            }
            RawDpcTaskBatchDispatch::Pending(pending) => {
                pending_raw_dpc_task_batch = Some(pending);
            }
        }
    } else if RAW_DPC_SESSION.with(|cell| cell.borrow().is_some()) {
        let closed_streams = match assemble_closed_dp_streams(coalesced_dp_runs) {
            Ok(streams) => streams,
            Err(incomplete) => {
                return Err(crate::guest_crash::raise_or_return_fault(
                    "dispatch_lle",
                    incomplete.to_string(),
                ));
            }
        };
        task_work = TaskWork::begin();
        for stream in closed_streams {
            if let Some(limit) = trace_limit {
                for segment in &stream.segments {
                    let traced = &segment.words[..segment.words.len().min(limit)];
                    eprintln!(
                        "[fn64-rsp-dpc] range [{:#010x}, {:#010x}) xbus={} words={traced:08x?}",
                        segment.start,
                        segment.end,
                        stream.source == fn64_render::RawDpcSource::XbusDmem,
                    );
                }
            }
            let (start, end) = stream.final_segment_range();
            let submission_result = if stream.segments.len() == 1 {
                with_host(|host| {
                    host.device_fabric
                        .request_dpc_submission(stream.dpc_source(), start, end)
                })
            } else {
                let request = [(stream.dpc_source(), start, end, stream.temporal_span())];
                with_host(|host| {
                    let mut reservation = host
                        .device_fabric
                        .reserve_dpc_submission_batch_with_temporal_spans(&request)?;
                    host.device_fabric
                        .activate_reserved_dpc_submission(&mut reservation)
                })
            };
            let submission = match submission_result {
                Ok(submission) => submission,
                Err(error) => {
                    return Err(crate::guest_crash::raise_or_return_fault(
                        "dispatch_lle",
                        format!("RSP DPC submission rejected: {error}"),
                    ));
                }
            };
            let Some(submission) = submission else {
                continue;
            };
            let rdp_started = gfx_started.map(|_| std::time::Instant::now());
            if let Some(work) = task_work.as_mut() {
                let words: Vec<u32> = stream
                    .segments
                    .iter()
                    .flat_map(|segment| segment.words.iter().copied())
                    .collect();
                work.count(&words);
            }
            let (transaction, ack) = LiveDpcTransaction::new(submission);
            let (full_sync, stream_observations) = dispatch_closed_dp_stream_via_session(
                rdram,
                stream,
                transaction,
                ack,
                deferred_dpc_history,
            )?;
            if let Some(started) = rdp_started {
                *raw_rdp_ns = raw_rdp_ns.saturating_add(started.elapsed().as_nanos() as u64);
            }
            dpc_observations.extend(stream_observations);
            if full_sync == fn64_render::DpFullSyncStatus::Reached {
                dp_full_sync = fn64_render::DpFullSyncStatus::Reached;
            }
        }
    } else {
        task_work = TaskWork::begin();
        for CoalescedDpRun {
            start,
            end,
            xbus,
            words,
            read_epoch_boundaries: _,
        } in coalesced_dp_runs
        {
            if let Some(limit) = trace_limit {
                let traced = &words[..words.len().min(limit)];
                eprintln!(
                "[fn64-rsp-dpc] range [{start:#010x}, {end:#010x}) xbus={xbus} words={traced:08x?}"
            );
            }
            let source = if xbus {
                fn64_runtime::DpcSubmissionSource::Dmem
            } else {
                fn64_runtime::DpcSubmissionSource::Rdram
            };
            let submission = match with_host(|host| {
                host.device_fabric
                    .request_dpc_submission(source, start, end)
            }) {
                Ok(submission) => submission,
                Err(error) => {
                    return Err(crate::guest_crash::raise_or_return_fault(
                        "dispatch_lle",
                        format!("RSP DPC submission rejected: {error}"),
                    ));
                }
            };
            let Some(submission) = submission else {
                continue;
            };
            let rdp_started = gfx_started.map(|_| std::time::Instant::now());

            if let Some(work) = task_work.as_mut() {
                work.count(&words);
            }
            let (mut transaction, ack) = LiveDpcTransaction::new(submission);
            // Always defer the GPU-completion wait here. RT64's queue is a
            // monotonic counter (`waitId <= workloadId`, rt64_workload_queue.cpp
            // :93), so waiting for a later submission's id also waits for every
            // earlier one -- there is no reordering risk from deferring past
            // this call. Nothing between here and this task's return reads
            // GPU-completed state: `full_sync`/`observation` are decided from
            // the submitted command bytes and the synchronous submit-time
            // status (`FrameStatus`/`DpFullSyncStatus`), not from waiting.
            // `Rt64Backend::present` flushes any outstanding workload before it
            // reads anything, which is the one place downstream that genuinely
            // needs completed state. Measured 2026-08-10 (render-benchmark
            // route, rt64 lane): waiting after every submission, when a task's
            // submissions were already fully merged by the loop above, was
            // costing ~11 ms/field with ZERO submissions actually deferred by
            // an earlier same-task-only version of this change -- the repeated
            // wait cost is paid ACROSS separate RSP tasks in one field
            // (sp_tasks ~2.9/field), which this field-wide (present-flushed)
            // version reaches and the earlier per-task version could not.
            let (full_sync, observation) = unsafe {
                dispatch_captured_raw_rdp(
                    rdram,
                    &words,
                    start,
                    end,
                    xbus,
                    false,
                    &mut transaction,
                    ack,
                )
            };
            if let Some(started) = rdp_started {
                *raw_rdp_ns = raw_rdp_ns.saturating_add(started.elapsed().as_nanos() as u64);
            }
            transaction.commit();
            dpc_observations.push(observation);
            if full_sync == fn64_render::DpFullSyncStatus::Reached {
                dp_full_sync = fn64_render::DpFullSyncStatus::Reached;
            }
        }
    }
    if let Some(work) = task_work {
        rdp_cost_shadow::finished(
            work.total(),
            Source::RspSync,
            with_host(|host| host.device_fabric.now().get()),
        );
    }

    Ok(SettledRspDpSubmissions {
        dp_full_sync,
        dpc_observations,
        pending_raw_dpc_task_batch,
        completed_guest_task_observation,
    })
}

/// Execute the admitted rspboot until control first reaches bytes loaded by
/// an IMEM DMA, then commit its memory, PC, and SP-status effects before an
/// optimized graphics/audio backend represents the ucode phase.
///
/// The phase boundary comes from the public SGI RSP guide's task protocol:
/// rspboot consumes the task header, loads the selected ucode into IMEM, and
/// starts that ucode. HLE backends consume the public `OSTask` contract, while
/// a transactional LLE fallback receives the complete non-memory machine
/// snapshot alongside the committed memory image.
pub(crate) unsafe fn dispatch_hle_rspboot(rdram: *mut u8, task_addr: RdramAddr) -> HleBootResult {
    const BOOT_CHUNK_STEPS: u64 = 1 << 12;
    const MAX_BOOT_STEPS: u64 = 1 << 20;

    let (mut dmem, mut imem, status, mut pc, imem_generation, rdram_len, static_aliases) =
        with_host(|host| {
            let fabric = &host.device_fabric;
            (
                *fabric.rsp_memory().bank(fn64_runtime::RspMemoryBank::Dmem),
                *fabric.rsp_memory().bank(fn64_runtime::RspMemoryBank::Imem),
                fabric.sp_status(),
                fabric.sp_pc(),
                fabric.rsp_memory().imem_generation(),
                host.runtime_rdram_len,
                host.sections.loaded_static_storage_ranges(),
            )
        });
    assert!(
        !rdram.is_null() && rdram_len != 0,
        "RSP HLE rspboot has no registered process RDRAM allocation"
    );
    let audio_task = fn64_runtime::OsTaskHeader::from_dmem(&dmem).task_type == M_AUDTASK;
    let (dma_ranges, _) = rsp_dma_storage_layout(rdram_len, static_aliases);
    #[cfg(feature = "recomp-rs")]
    let catalog_writer = crate::recompiled::begin_catalog_nested_writer(
        unsafe { std::slice::from_raw_parts(rdram, rdram_len) },
        "RSP HLE rspboot execution",
    );
    let rdram_slice = unsafe { std::slice::from_raw_parts_mut(rdram, rdram_len) };
    let mut machine = fn64_audio::rsp::runtime::RspMachine::new(rdram_slice);
    machine.set_dma_rdram_ranges(dma_ranges);
    if has_gpu_resident_ranges() {
        machine.set_rdram_coherence_hook(Box::new(GpuResidentRspCoherenceHook));
    }
    machine.load_dmem_logical(&dmem);
    begin_rsp_interpreter_phase(task_interpreter_owner(task_addr), &mut machine);
    let mut total_steps = 0u64;
    let mut total_rsp_cycles = 0u64;
    let mut overlays = 0u64;
    let mut loaded_spans = Vec::new();
    let mut replacements = Vec::new();

    loop {
        let execution_pc = if machine.ctx.resume_address != 0 {
            0x1000 | (machine.ctx.resume_address & 0x0fff)
        } else {
            0x1000 | (pc & 0x0fff)
        };
        if loaded_spans
            .iter()
            .copied()
            .any(|span: fn64_audio::rsp::runtime::ImemDmaSpan| span.contains_pc(execution_pc))
        {
            pc = execution_pc;
            break;
        }

        let words: Vec<u32> = imem
            .chunks_exact(4)
            .map(|bytes| u32::from_be_bytes(bytes.try_into().expect("four IMEM bytes")))
            .collect();
        let budget = if loaded_spans.is_empty() {
            BOOT_CHUNK_STEPS
        } else {
            1
        };
        let result = fn64_audio::rsp::run_imem(&words, pc, &mut machine, budget);
        total_steps = total_steps
            .checked_add(result.steps)
            .expect("RSP rspboot step counter overflow");
        total_rsp_cycles = total_rsp_cycles.saturating_add(result.rsp_cycles);
        let imem_word_0 = u32::from_be_bytes(imem[0..4].try_into().expect("one IMEM word"));
        let task_boot = u32::from_be_bytes(dmem[0x0fc8..0x0fcc].try_into().expect("OSTask boot"));
        let task_boot_size =
            u32::from_be_bytes(dmem[0x0fcc..0x0fd0].try_into().expect("OSTask boot size"));
        let task_ucode = u32::from_be_bytes(dmem[0x0fd0..0x0fd4].try_into().expect("OSTask ucode"));
        assert!(
            total_steps <= MAX_BOOT_STEPS,
            "RSP HLE rspboot exceeded deterministic {MAX_BOOT_STEPS}-instruction bound at PC \
             {:#06x}; IMEM[0]={imem_word_0:#010x}, SP status={status:#010x}, admitted OSTask \
             boot={task_boot:#010x}/size={task_boot_size:#x}, ucode={task_ucode:#010x}",
            result.pc,
        );
        pc = result.pc;
        match result.reason {
            fn64_audio::rsp::RspExitReason::ImemDmaWrite => machine.complete_imem_dma_write(&imem),
            fn64_audio::rsp::RspExitReason::SwapOverlay => {
                loaded_spans.push(machine.pending_imem_dma_span());
                machine.complete_imem_dma(&mut imem);
                overlays = overlays
                    .checked_add(1)
                    .expect("RSP rspboot IMEM generation counter overflow");
                replacements.push(PendingImemReplacement {
                    generation: imem_generation
                        .checked_add(overlays)
                        .expect("RSP rspboot IMEM generation evidence overflow"),
                    image: imem,
                    recognized_family: None,
                });
            }
            fn64_audio::rsp::RspExitReason::StepLimit => {}
            fn64_audio::rsp::RspExitReason::Broke => panic!(
                "RSP HLE rspboot reached BREAK before entering DMA-loaded ucode at PC {:#06x}",
                result.pc
            ),
            reason => panic!(
                "RSP HLE rspboot stopped at PC {:#06x} after {total_steps} instructions: {reason:?}",
                result.pc
            ),
        }
    }

    dmem = machine.dmem_logical();
    let task = os_task_header_from_words(|field| {
        let start = 0x0fc0 + field;
        u32::from_be_bytes(
            dmem[start..start + 4]
                .try_into()
                .expect("four OSTask DMEM bytes"),
        )
    });
    let sp_interrupt_effect = machine.take_sp_interrupt_effect();
    let dp_start_written = machine.take_dp_start_written();
    let dp_submissions = machine.take_dp_submissions();
    let machine_state = machine.snapshot_state();
    let final_architectural_state = machine_state.architectural_state().clone();
    assert!(
        dp_submissions.is_empty(),
        "RSP HLE rspboot submitted {} DPC range(s) before entering ucode",
        dp_submissions.len()
    );
    let rdram_writes = machine.take_rdram_writes();
    census_unpopulated_sp_dma(&mut machine);
    drop(machine);

    invalidate_rsp_writes(&rdram_writes);
    crate::ai_stages::note_rsp_writes(rdram_slice, &rdram_writes, audio_task);
    commit_rsp_rdram_writes(
        RspWriterCommitSourceV1::Interpreter {
            owner: task_interpreter_owner(task_addr),
        },
        rdram_slice,
        &rdram_writes,
    );
    #[cfg(feature = "recomp-rs")]
    catalog_writer.commit(unsafe { std::slice::from_raw_parts(rdram, rdram_len) });
    commit_rsp_memory_state(
        &dmem,
        &imem,
        overlays,
        rsp_execution_state_from_architectural(&final_architectural_state, pc & 0x0ffc),
        dp_start_written,
    );
    apply_rsp_sp_interrupt_effect(sp_interrupt_effect);
    let committed_generation = with_host(|host| host.device_fabric.rsp_memory().imem_generation());
    assert_eq!(
        committed_generation,
        imem_generation
            .checked_add(overlays)
            .expect("RSP rspboot IMEM generation evidence overflow"),
        "RSP rspboot IMEM replacement count diverged from the committed fabric generation"
    );
    record_rsp_rdp_observations(
        replacements
            .into_iter()
            .map(
                |replacement| RspRdpObservationKind::ImemReplacementCommitted {
                    task_addr,
                    imem_generation: replacement.generation,
                    text_sha256: imem_sha256(&replacement.image),
                },
            )
            .collect(),
    );
    HleBootResult {
        rsp_cycles: total_rsp_cycles.max(1),
        task,
        machine_state,
    }
}

#[test]
fn perf_paced_audio_accounts_for_both_exits_without_recounting_steps() {
    use fn64_runtime::{RspMemAddr, RspMemoryBank};

    crate::load_rom(vec![0; 64]);
    let mut rdram = vec![0; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
    // 2,100 decrement/branch pairs. A branch includes its delay slot.
    let program = [0x2402_0834u32, 0x2442_ffff, 0x1440_fffe, 0, 0x0000_000d];
    let imem: Vec<_> = program.into_iter().flat_map(u32::to_be_bytes).collect();
    // SAFETY: teardown precedes drop of this allocation.
    unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
    with_host(|host| {
        let memory = host.device_fabric.rsp_memory_mut();
        memory
            .write_bytes(RspMemAddr::from_parts(RspMemoryBank::Imem, 0), &imem)
            .unwrap();
        memory
            .write_bytes(
                RspMemAddr::from_parts(
                    RspMemoryBank::Dmem,
                    fn64_runtime::OS_TASK_DMEM_OFFSET as u16,
                ),
                &M_AUDTASK.to_be_bytes(),
            )
            .unwrap();
    });
    crate::pi::set_live_sp_pc(0);
    record_pump_stages(true);
    #[cfg(feature = "field-costs")]
    fn64_runtime::field_costs::begin(crate::thread_cpu_time);
    assert!(crate::pi::write_live_device_mmio(0xFFFF_FFFF_A404_0010, 1));
    let first = pump_totals().rsp.paced_audio;
    assert_eq!(first.suspended.segments, 1);
    assert_eq!(first.suspended.steps, 4096);
    assert_eq!(first.terminal.segments, 0);
    let _ = crate::advance_virtual_time(rsp_wait_deadline().unwrap());
    let after = pump_totals().rsp;
    #[cfg(feature = "field-costs")]
    {
        use fn64_runtime::field_costs::{finish, Sound};
        let field = finish();
        let recorded = [
            after.paced_audio.suspended,
            after.paced_audio.terminal,
            after.other_audio.suspended,
            after.other_audio.terminal,
        ];
        assert_eq!(field.steps, recorded.map(|part| part.steps));
        for (bucket, part) in field.audio.iter().zip(recorded) {
            assert_eq!(bucket.enclosing.calls, part.segments);
        }
        for bucket in &field.audio[..2] {
            assert_eq!(bucket.parts[Sound::Execute as usize].calls, 1);
            assert_eq!(bucket.parts[Sound::Commit as usize].calls, 1);
            assert_eq!(
                bucket.parts.iter().map(|p| p.wall_ns).sum::<u64>(),
                bucket.enclosing.wall_ns
            );
        }
        assert_eq!(
            field.audio[2].enclosing.calls + field.audio[3].enclosing.calls,
            0
        );
    }
    let last = after.paced_audio.terminal;
    assert_eq!(last.segments, 1);
    assert_eq!(last.steps, 4202 - 4096);
    assert_eq!(after.paced_audio.suspended.steps, first.suspended.steps);
    assert_eq!(after.non_audio.terminal.segments, 0);
    assert_eq!(
        pump_totals().nested_ns,
        0,
        "neither segment ran inside an executor step"
    );
    for part in [first.suspended, last] {
        assert!(part.interpreter_ns > 0 && part.interpreter_ns <= part.wall_ns);
    }
    record_pump_stages(false);
    let _ = crate::teardown_and_reset_session();
}

#[test]
fn xbus_last_word_reaches_the_renderer_once_after_dmem_reuse() {
    use fn64_runtime::{RspMemAddr, RspMemoryBank};

    crate::load_rom(Vec::new());
    let mut rdram = vec![0; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
    let (backend, session) = fn64_render_wgpu::WgpuBackend::try_new().unwrap();
    set_render_backend(Box::new(backend), rdram.len());
    set_raw_dpc_session(session);
    let full_sync = 0xe900_0000_0000_0000u64.to_be_bytes();
    let program = [
        0x2402_0ff8u32,
        0x4082_4000, // START = 0xff8
        0x2403_0002,
        0x4083_5800, // select XBUS
        0x2404_1000,
        0x4084_4800, // END = 0x1000
        0xac00_0ff8, // overwrite the opcode before BREAK
        0x4084_4800, // repeat END
        0x0000_000d,
    ];
    let imem: Vec<_> = program.into_iter().flat_map(u32::to_be_bytes).collect();
    let first = with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
        let memory = host.device_fabric.rsp_memory_mut();
        memory
            .write_bytes(
                RspMemAddr::from_parts(RspMemoryBank::Dmem, 0xff8),
                &full_sync,
            )
            .unwrap();
        memory
            .write_bytes(RspMemAddr::from_parts(RspMemoryBank::Imem, 0), &imem)
            .unwrap();
        host.device_fabric.evidence_snapshot().next_event_sequence
    });
    let result =
        unsafe { dispatch_lle_task(rdram.as_mut_ptr(), None, false, None, None, None, None) };
    assert_eq!(result.dp_full_sync, fn64_render::DpFullSyncStatus::Reached);
    with_host(|host| {
        let fabric = &host.device_fabric;
        assert_eq!(
            &fabric.rsp_memory().bank(RspMemoryBank::Dmem)[0xff8..],
            &[0; 8]
        );
        let state = fabric.snapshot();
        assert_eq!(
            (state.dpc_start, state.dpc_current, state.dpc_end),
            (0xff8, 0x1000, 0x1000)
        );
        assert!(state.pending_dpc.is_none());
        // One fabric token. A batch also reserves a site and interrupt for FullSync.
        let span = if raw_dpc_task_batch_enabled() { 3 } else { 1 };
        assert_eq!(
            host.device_fabric.evidence_snapshot().next_event_sequence,
            first + span
        );
    });
    let events = crate::copy_rsp_rdp_observations();
    assert!(!events.is_empty());
    if raw_dpc_task_batch_enabled() {
        assert_eq!(events.len(), 1);
    }
    for event in events {
        assert_eq!(
            event.kind,
            RspRdpObservationKind::XbusDpcCommitted {
                start: 0xff8,
                end: 0x1000,
                command_sha256: Sha256::digest(full_sync).into(),
            }
        );
    }
    drop_backends();
    with_host(|host| {
        host.runtime_rdram = std::ptr::null_mut();
        host.runtime_rdram_len = 0;
    });
}

/// Counts SP DMA that reached past installed RDRAM, which the runtime completes
/// as hardware does (reads return zero, writes are discarded). Keyed by 1 MiB
/// region like the CPU-side `*.rdram_unpopulated_*` ids, so a guest that sweeps
/// the window adds a few keys. Also counts XBUS DPC ranges longer than DMEM,
/// which fetch nothing (docs/HARDWARE-AMBIGUITY.md section 8).
fn census_unpopulated_sp_dma(machine: &mut fn64_audio::rsp::runtime::RspMachine<'_>) {
    use fn64_audio::rsp::runtime::RspDmaDirection;
    for dma in machine.take_unpopulated_dma() {
        let id = match dma.direction {
            RspDmaDirection::Read => "read.rsp_dma_unpopulated_zero",
            RspDmaDirection::Write => "write.rsp_dma_unpopulated_drop",
        };
        fn64_diag::hit_words(
            fn64_diag::Kind::Unmodeled,
            id,
            &[u64::from(dma.first_dram_address) & !0xF_FFFF],
        );
    }
    for _ in 0..machine.take_xbus_ranges_longer_than_dmem() {
        fn64_diag::hit(fn64_diag::Kind::Unmodeled, "write.xbus_dpc_end_past_dmem_fetches_nothing");
    }
}
