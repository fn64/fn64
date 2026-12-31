//! Forced-interleaving oracle for the raw-DPC handoff: the XBUS DMEM fetch
//! ends at handoff, and DP retires at a workload-derived deadline no matter
//! when the worker finishes.
//!
//! With task batching disabled the same XBUS programs publish both members
//! synchronously. Only SP and the following DP interrupt wait for guest time
//! (see dispatch_lle_task and DeviceFabric::finish_rcp_task).
//!
//! The threaded raw-DPC path hands an RSP task's coalesced DPC runs to the
//! `fn64-rdp` worker as immutable owned command words. Handoff clears
//! `DPC_STATUS_DMA_BUSY` and advances CURRENT to member 0's END, so a
//! following RSP boot (`rspboot_waits_for_live_dmem_dpc`) never waits on the
//! worker; CMD_BUSY stays set until the retirement deadline fixed at handoff.
//!
//! Every worker interleaving here is forced, not timed: the real `WgpuBackend` runs
//! on the real worker but blocks inside `execute_raw_dpc_task_batch` until the
//! test releases it (`audio_priority_join::GatedRawDpcBackend`). Guest time
//! moves only through `advance_virtual_time`. No assertion depends on host
//! wall time, so host load cannot change any result.
//!
//! The fixture is the proven two-member XBUS batch (`start_gated_batch`):
//! member 0 at DMEM `0x100..0x120` (TMEM load), member 1 at `0x200..0x228`
//! (TMEM load + FullSync).

use super::audio_priority_join::{
    device_now, dispatch_and_park_gated_task, dp_pending, forbid_blocking_join,
    register_gated_threaded_backend, start_gated_batch, wait_for_batch_body, write_imem_program,
    GateHandles, ParkedBatch, PUBLISHED_TMEM_LEN, SP_MASTER_CYCLES, SP_RSP_CYCLES,
};
use super::*;

mod graphics_pi;

const MEMBER0: (u32, u32) = (0x100, 0x120);
const MEMBER1: (u32, u32) = (0x200, 0x228);
const DPC_BUSY_BITS: u32 = fn64_runtime::DPC_STATUS_END_VALID
    | fn64_runtime::DPC_STATUS_DMA_BUSY
    | fn64_runtime::DPC_STATUS_CMD_BUSY;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GuestDpc {
    start: u32,
    end: u32,
    current: u32,
    status: u32,
}

/// The four DPC registers exactly as a guest CPU load observes them.
fn guest_dpc() -> GuestDpc {
    let read = |offset: u64| {
        crate::pi::read_raw_mmio_word(0xFFFF_FFFF_A410_0000 + offset)
            .expect("DPC registers are mapped")
    };
    GuestDpc {
        start: read(0x0),
        end: read(0x4),
        current: read(0x8),
        status: read(0xC),
    }
}

/// When the gated worker is allowed to finish, relative to guest time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkerFinish {
    /// Released and finished before guest time moves at all.
    AtHandoff,
    /// Released and finished 40,000 cycles after handoff.
    After40kCycles,
    /// Released only once the emulation thread has begun its blocking join
    /// at the deadline.
    AfterJoinBlocks,
}

const LATE_WORKER_CYCLES: u64 = 40_000;

#[derive(Clone, Copy)]
enum PendingGuestWrites {
    None,
    /// A later RSP task's boot overwrites both members' DMEM command words,
    /// and a later writer replaces the texture source the batch loads.
    OverwriteCommandsAndTextureSource,
}

struct RunObservation {
    parked: ParkedBatch,
    pending: GuestDpc,
    rspboot_waits: bool,
    /// Guest DPC one cycle before the deadline.
    before_deadline: GuestDpc,
    dp_before_deadline: bool,
    /// Guest DPC at the deadline.
    retired: GuestDpc,
    dp_at_deadline: bool,
    batch: crate::RenderBatchObservation,
    tmem: Vec<Vec<Option<u8>>>,
}

/// Run `body` on a fresh emulation thread. The executor's clock is
/// thread-local and survives `load_rom`, so one thread per run keeps every
/// run's guest time starting from zero.
fn on_fresh_emulation_thread<T: Send + 'static>(body: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::spawn(body)
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

fn overwrite_inputs(rdram: &mut [u8]) {
    with_host(|host| {
        let memory = host.device_fabric.rsp_memory_mut();
        for (start, end) in [MEMBER0, MEMBER1] {
            memory
                .write_bytes(
                    fn64_runtime::RspMemAddr::from_parts(
                        fn64_runtime::RspMemoryBank::Dmem,
                        u16::try_from(start).unwrap(),
                    ),
                    &vec![0xa5; (end - start) as usize],
                )
                .unwrap();
        }
    });
    let mut view = fn64_runtime::RdramViewMut::from_storage(rdram);
    for offset in 0..u32::from(PUBLISHED_TMEM_LEN) {
        view.write_u8(RdramAddr::from_offset(TEXTURE_SOURCE_ADDR + offset), 0xa5);
    }
}

enum ImmediateCase {
    Fetch,
    Overwrite,
    Completion,
    LaterGraphics,
    Stores(Vec<GuestStore>),
}

fn check_immediate(case: ImmediateCase) {
    on_fresh_emulation_thread(move || {
        crate::load_rom(Vec::new());
        crate::set_render_batch_observation_enabled(true);
        let mut rdram = rdram_with_texture_source();
        let gate = register_gated_threaded_backend(rdram.len());
        with_host(|host| {
            host.runtime_rdram = rdram.as_mut_ptr();
            host.runtime_rdram_len = rdram.len();
            host.device_fabric.set_trace_enabled(true);
        });
        let poison = poison_fill_target(&mut rdram);
        let first = match case {
            ImmediateCase::Stores(_) => overlap_member0_words(),
            _ => one_load_block_words(),
        };
        let members = [first, one_load_block_then_full_sync_words()];
        stage_members(&members);
        let task = RdramAddr::from_offset(0);
        install_running_task_lineage(task, RspTaskAdmissionGeneration::first());
        let result = unsafe {
            dispatch_lle_task(
                rdram.as_mut_ptr(),
                Some(task),
                false,
                None,
                None,
                None,
                None,
            )
        };
        assert!(result.pending_raw_dpc_task_batch.is_none());
        assert_eq!(result.dp_full_sync, fn64_render::DpFullSyncStatus::Reached);
        gate.assert_immediate_xbus([(MEMBER0.0, &members[0]), (MEMBER1.0, &members[1])]);
        let published = guest_dpc();
        assert_eq!((published.start, published.end), MEMBER1);
        assert_eq!(published.current, MEMBER1.1);
        assert_ne!(published.status & fn64_runtime::DPC_STATUS_XBUS_DMEM_DMA, 0);
        assert_eq!(published.status & DPC_BUSY_BITS, 0);
        assert!(!rspboot_waits_for_live_dmem_dpc(published.status));
        let tmem = gate.published_tmem.lock().unwrap().clone();
        assert_eq!(tmem.len(), 2);
        for image in &tmem {
            assert!(image.iter().any(Option::is_some));
            assert_tmem_came_from_initial_source(image);
        }

        let now = device_now();
        let sp_at = now + SP_MASTER_CYCLES;
        let dp_at = sp_at + 1;
        crate::pi::start_live_rcp_task_with_latency(
            rcp_completion_plan(result.dp_full_sync, "immediate XBUS"),
            SP_RSP_CYCLES,
        )
        .unwrap();
        retire_rsp_task_lineage_after_synchronous_result(task, "immediate XBUS");
        with_host(|host| {
            use fn64_runtime::device::ScheduledDeviceEventKind::{Dp, Sp};
            let scheduled = host.device_fabric.evidence_snapshot().scheduled_events;
            let events: Vec<_> = scheduled.iter().map(|e| (e.at.get(), e.kind)).collect();
            assert_eq!(events, [(sp_at, Sp), (dp_at, Dp)]);
        });
        let forbidden = forbid_blocking_join("immediate XBUS has no worker batch");
        let expected =
            check_immediate_guest_access(case, &mut rdram, now, published, &tmem, poison);
        crate::advance_virtual_time(sp_at);
        assert!(!dp_pending());
        assert_eq!(read_fill_target_logical(&rdram), expected);
        crate::advance_virtual_time(dp_at);
        forbidden.disarm();
        assert!(dp_pending());
        assert_eq!(guest_dpc(), published);
        assert_eq!(read_fill_target_logical(&rdram), expected);
        assert_eq!(*gate.published_tmem.lock().unwrap(), tmem);
        assert_completions(sp_at, dp_at);
        let mut batches = Vec::new();
        crate::drain_render_batch_observations(&mut batches);
        assert!(batches.is_empty());
        teardown();
        gate.assert_final_tmem(&tmem[1]);
    });
}

fn check_immediate_guest_access(
    case: ImmediateCase,
    rdram: &mut [u8],
    now: u64,
    published: GuestDpc,
    tmem: &[Vec<Option<u8>>],
    mut expected: Vec<u8>,
) -> Vec<u8> {
    match case {
        ImmediateCase::Fetch => {
            crate::advance_virtual_time(now + 1);
            assert_eq!(guest_dpc(), published);
        }
        ImmediateCase::Overwrite => {
            assert!(tmem.iter().flatten().flatten().all(|byte| *byte != 0xa5));
            overwrite_inputs(rdram);
        }
        ImmediateCase::Completion => {
            crate::advance_virtual_time(now + LATE_WORKER_CYCLES);
            assert!(!dp_pending());
        }
        ImmediateCase::LaterGraphics => {
            crate::advance_virtual_time(now + 1_000);
            crate::task_dispatch::join_async_lle_render_task(
                crate::RenderBatchJoinCause::LaterGraphics,
            );
            crate::advance_virtual_time(now + 1_001);
            assert!(!dp_pending(), "no worker retirement to pull forward");
        }
        ImmediateCase::Stores(stores) => {
            let filled = rdp_wins_inside_rect(&expected);
            assert_ne!(filled, expected);
            assert_eq!(read_fill_target_logical(rdram), filled);
            expected = filled;
            for store in stores {
                let offset = pixel_offset(store.x, store.y);
                assert_ne!(halfword_at(&expected, store.x, store.y), store.value);
                guest_store16(rdram, store.x, store.y, store.value);
                expected[offset..offset + 2].copy_from_slice(&store.value.to_be_bytes());
            }
            assert_eq!(read_fill_target_logical(rdram), expected);
        }
    }
    expected
}

fn assert_completions(sp_at: u64, dp_at: u64) {
    with_host(|host| {
        use fn64_runtime::{DeviceTraceKind, RcpTaskCompletion};
        let completions: Vec<_> = host
            .device_fabric
            .trace()
            .iter()
            .filter_map(|event| match event.kind {
                DeviceTraceKind::RcpTaskComplete(source) => Some((event.at.get(), source)),
                _ => None,
            })
            .collect();
        assert_eq!(
            completions,
            [
                (sp_at, RcpTaskCompletion::Sp),
                (dp_at, RcpTaskCompletion::Dp)
            ]
        );
        assert!(host.device_fabric.next_deadline().is_none());
    });
}

fn run(finish: WorkerFinish, writes: PendingGuestWrites) -> RunObservation {
    on_fresh_emulation_thread(move || {
        crate::set_render_batch_observation_enabled(true);
        run_on_this_thread(finish, writes)
    })
}

fn run_on_this_thread(finish: WorkerFinish, writes: PendingGuestWrites) -> RunObservation {
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    let gate: GateHandles = register_gated_threaded_backend(rdram.len());
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    let parked = start_gated_batch(&mut rdram, &gate, SP_RSP_CYCLES);
    assert!(SP_MASTER_CYCLES > LATE_WORKER_CYCLES);
    assert_eq!(
        parked.deadline,
        parked.handoff_at + SP_MASTER_CYCLES + 1,
        "the SP floor dominates this fixture's workload estimate"
    );

    // The worker provably holds the batch here.
    let pending = guest_dpc();
    let rspboot_waits = rspboot_waits_for_live_dmem_dpc(pending.status);
    assert_eq!(
        with_host(|host| host.device_fabric.outstanding_dpc_retirement())
            .map(|retirement| retirement.deadline().get()),
        Some(parked.deadline),
        "the retirement is scheduled at handoff, before the worker replies"
    );
    assert!(!dp_pending());

    if let PendingGuestWrites::OverwriteCommandsAndTextureSource = writes {
        overwrite_inputs(&mut rdram);
    }

    let release = |gate: &GateHandles| {
        gate.release.send(()).unwrap();
        wait_for_batch_body(gate);
    };
    match finish {
        WorkerFinish::AtHandoff => release(&gate),
        WorkerFinish::After40kCycles => {
            let forbidden = forbid_blocking_join("late worker, before release");
            crate::advance_virtual_time(parked.handoff_at + LATE_WORKER_CYCLES);
            forbidden.disarm();
            assert!(crate::task_dispatch::async_lle_render_pending());
            release(&gate);
        }
        WorkerFinish::AfterJoinBlocks => {}
    }

    let forbidden = forbid_blocking_join("one cycle before the deadline");
    crate::advance_virtual_time(parked.deadline - 1);
    forbidden.disarm();
    assert!(crate::task_dispatch::async_lle_render_pending());
    let before_deadline = guest_dpc();
    let dp_before_deadline = dp_pending();

    if finish == WorkerFinish::AfterJoinBlocks {
        let release = gate.release.clone();
        crate::task_dispatch::set_before_blocking_render_join_hook(move || {
            release.send(()).unwrap();
        });
    }
    crate::advance_virtual_time(parked.deadline);
    assert_eq!(device_now(), parked.deadline);
    assert!(!crate::task_dispatch::async_lle_render_pending());
    let retired = guest_dpc();
    let dp_at_deadline = dp_pending();
    let mut batches = Vec::new();
    crate::drain_render_batch_observations(&mut batches);
    let [batch] = <[_; 1]>::try_from(batches).expect("one batch observation");
    let tmem = gate.published_tmem.lock().unwrap().clone();
    drop(gate);
    teardown();
    RunObservation {
        parked,
        pending,
        rspboot_waits,
        before_deadline,
        dp_before_deadline,
        retired,
        dp_at_deadline,
        batch,
        tmem,
    }
}

/// While a DMEM-sourced transaction is pending, a cleared DMA_BUSY claims the
/// command fetch has finished. The *RSP Programmer's Guide* "RDP command
/// buffer operation" (p. 100) has command DMA advance CURRENT eight bytes per
/// transfer until it reaches END, and `docs/RDP-SILICON-VECTORS.md` separates
/// that ingestion progress from FullSync retirement. A finished fetch with
/// CURRENT still at START is therefore a state no guest can reconcile.
fn assert_fetch_state_is_self_consistent(dpc: GuestDpc) {
    let pending = dpc.status & fn64_runtime::DPC_STATUS_CMD_BUSY != 0;
    let fetch_done = dpc.status & fn64_runtime::DPC_STATUS_DMA_BUSY == 0;
    if pending && fetch_done {
        assert_eq!(
            dpc.current, dpc.end,
            "DMA_BUSY is clear while CMD_BUSY is set, but CURRENT {:#x} has not reached END \
             {:#x}: {dpc:x?}",
            dpc.current, dpc.end
        );
    }
}

#[test]
fn handoff_ends_the_fetch_and_keeps_the_command_busy_until_the_deadline() {
    if xbus_batch_requested() {
        assert_batched_fetch();
    } else {
        check_immediate(ImmediateCase::Fetch);
    }
}

fn assert_batched_fetch() {
    let observed = run(WorkerFinish::AtHandoff, PendingGuestWrites::None);

    // Only member 0 is guest-visible while pending; the RSP program's later
    // member-1 START/END writes land when the batch commits.
    assert_eq!((observed.pending.start, observed.pending.end), MEMBER0);
    assert_ne!(
        observed.pending.status & fn64_runtime::DPC_STATUS_XBUS_DMEM_DMA,
        0
    );
    assert_fetch_state_is_self_consistent(observed.pending);
    assert_eq!(
        observed.pending.status & DPC_BUSY_BITS,
        fn64_runtime::DPC_STATUS_END_VALID | fn64_runtime::DPC_STATUS_CMD_BUSY,
        "handoff clears DMA_BUSY only"
    );
    assert_eq!(observed.pending.current, MEMBER0.1);
    assert!(!observed.rspboot_waits);
    assert_eq!(
        observed.before_deadline, observed.pending,
        "nothing guest-visible changes before the deadline, even with the worker finished"
    );
    assert!(!observed.dp_before_deadline);

    assert_eq!(
        observed.retired,
        GuestDpc {
            start: MEMBER1.0,
            end: MEMBER1.1,
            current: MEMBER1.1,
            status: observed.retired.status & !DPC_BUSY_BITS,
        }
    );
    assert_ne!(
        observed.retired.status & fn64_runtime::DPC_STATUS_XBUS_DMEM_DMA,
        0
    );
    assert!(observed.dp_at_deadline);
}

/// Guest overwrites of both members' DMEM command words and of the RDRAM
/// texture source, made after handoff and before retirement, cannot reach the
/// worker's owned inputs.
#[test]
fn guest_overwrites_after_fetch_handoff_cannot_change_the_rendered_batch() {
    if xbus_batch_requested() {
        assert_batched_overwrites();
    } else {
        check_immediate(ImmediateCase::Overwrite);
    }
}

fn assert_batched_overwrites() {
    let reference = run(WorkerFinish::AtHandoff, PendingGuestWrites::None);
    let overwritten = run(
        WorkerFinish::AfterJoinBlocks,
        PendingGuestWrites::OverwriteCommandsAndTextureSource,
    );

    assert_eq!(reference.tmem.len(), 2, "one publication per member");
    assert!(reference.tmem.iter().flatten().any(Option::is_some));
    assert!(
        reference
            .tmem
            .iter()
            .flatten()
            .flatten()
            .all(|byte| *byte != 0xa5),
        "the reference must not contain the overwrite byte, or the comparison is vacuous"
    );
    assert_eq!(overwritten.tmem, reference.tmem);
    assert_eq!(overwritten.retired, reference.retired);
}

/// **DP lands at the exact workload deadline whether the worker finishes at
/// handoff, 40,000 cycles later, or only after the emulation thread has begun
/// blocking on it.** An early worker never retires before `deadline - 1`.
/// Host speed changes only how long the deadline join waits.
#[test]
fn dp_retires_at_the_workload_deadline_however_late_the_worker_finishes() {
    if xbus_batch_requested() {
        assert_batched_deadline();
    } else {
        check_immediate(ImmediateCase::Completion);
    }
}

fn assert_batched_deadline() {
    let runs: Vec<(WorkerFinish, RunObservation)> = [
        WorkerFinish::AtHandoff,
        WorkerFinish::After40kCycles,
        WorkerFinish::AfterJoinBlocks,
    ]
    .into_iter()
    .map(|finish| (finish, run(finish, PendingGuestWrites::None)))
    .collect();

    let (_, first) = &runs[0];
    for (finish, observed) in &runs {
        assert_eq!(
            observed.parked.deadline - observed.parked.handoff_at,
            first.parked.deadline - first.parked.handoff_at,
            "{finish:?}: the deadline is a function of the workload alone"
        );
        assert!(
            !observed.dp_before_deadline,
            "{finish:?}: DP before deadline-1"
        );
        assert_ne!(
            observed.before_deadline.status & fn64_runtime::DPC_STATUS_CMD_BUSY,
            0,
            "{finish:?}"
        );
        assert!(observed.dp_at_deadline, "{finish:?}: DP at the deadline");
        assert_eq!(observed.retired, first.retired, "{finish:?}");
        assert_eq!(observed.tmem, first.tmem, "{finish:?}");
        assert_eq!(
            observed.batch.join.map(|join| join.cause),
            Some(crate::RenderBatchJoinCause::RdpDeadline),
            "{finish:?}: the only join is the deadline's"
        );
        assert_eq!(
            observed.batch.completion_cycle.get() - observed.parked.handoff_at,
            first.batch.completion_cycle.get() - first.parked.handoff_at,
            "{finish:?}"
        );
    }
}

/// A later graphics task joins the outstanding batch and pulls its retirement
/// in to the next cycle, ahead of its workload deadline, so the new task's
/// handoff queues behind it.
#[test]
fn a_later_graphics_task_pulls_the_retirement_to_the_next_cycle() {
    if xbus_batch_requested() {
        assert_batched_later_graphics();
    } else {
        check_immediate(ImmediateCase::LaterGraphics);
    }
}

fn assert_batched_later_graphics() {
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    let gate = register_gated_threaded_backend(rdram.len());
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    let parked = start_gated_batch(&mut rdram, &gate, SP_RSP_CYCLES);
    let forbidden = forbid_blocking_join("before the later graphics task");
    crate::advance_virtual_time(parked.handoff_at + 1_000);
    forbidden.disarm();

    let release = gate.release.clone();
    crate::task_dispatch::set_before_blocking_render_join_hook(move || {
        release.send(()).unwrap();
    });
    crate::task_dispatch::join_async_lle_render_task(crate::RenderBatchJoinCause::LaterGraphics);
    let now = device_now();
    assert_eq!(now, parked.handoff_at + 1_000);
    assert!(!crate::task_dispatch::async_lle_render_pending());
    assert_eq!(
        with_host(|host| host
            .device_fabric
            .pending_dpc_retirements()
            .last()
            .map(|r| r.deadline().get())),
        Some(now + 1),
        "LaterGraphics pulls the retirement to now+1"
    );
    assert!(now + 1 < parked.deadline);
    assert!(!dp_pending());
    crate::advance_virtual_time(now + 1);
    assert!(dp_pending());
    drop(gate);
    teardown();
}

// ---------------------------------------------------------------------
// Render-target overlap: guest CPU stores into the batch's color image while
// the worker owns the batch.
//
// Ordering authority. The public *RDP Command Summary*, "Sync Full" (p. 41),
// states that FullSync waits for preceding DRAM-buffer reads and writes, and
// `docs/RDP-SILICON-VECTORS.md` reads the resulting DP interrupt as the
// effects-retirement observation. No allowed source orders an RDP color-image
// write against a CPU store to the same bytes made before that interrupt, so
// the overlapping cases below have no documented winner; the tests pin which
// one fn64 picks. A store outside
// every declared write range has a documented outcome: the RDP never writes
// it, so it must survive.
// ---------------------------------------------------------------------

const OVERLAP_FILL_COLOR: u32 = 0x213c_4d59;
/// Inclusive pixel rectangle of the partial fill in member 0.
const RECT_X: (u32, u32) = (4, 11);
const RECT_Y: (u32, u32) = (2, 4);
const MEMBERS: [u16; 2] = [0x100, 0x200];

fn overlap_member0_words() -> Vec<u32> {
    let mut words = one_load_block_words();
    words.extend(fill_cycle_other_mode());
    words.extend(set_color_image_rgba16());
    words.extend(set_fill_color(OVERLAP_FILL_COLOR));
    words.extend(fill_rectangle(RECT_X.0, RECT_Y.0, RECT_X.1, RECT_Y.1));
    words
}

fn in_rect(x: u32, y: u32) -> bool {
    (RECT_X.0..=RECT_X.1).contains(&x) && (RECT_Y.0..=RECT_Y.1).contains(&y)
}

fn pixel_offset(x: u32, y: u32) -> usize {
    ((y * FILL_TARGET_WIDTH + x) * 2) as usize
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OverlapClass {
    /// Inside the color image, outside every declared write range.
    Disjoint,
    /// One contiguous store run that straddles the rectangle's left edge.
    PartialOverlap,
    /// Exactly one declared row range of the rectangle.
    Identical,
}

#[derive(Clone, Copy, Debug)]
struct GuestStore {
    class: OverlapClass,
    x: u32,
    y: u32,
    value: u16,
}

fn overlap_stores() -> Vec<GuestStore> {
    let mut stores = Vec::new();
    let disjoint = 0x7a01;
    for (x, y) in [
        (RECT_X.0 - 1, RECT_Y.0),
        (RECT_X.1 + 1, RECT_Y.0),
        (RECT_X.0, RECT_Y.0 - 1),
        (RECT_X.0, RECT_Y.1 + 1),
        (0, 0),
    ] {
        stores.push(GuestStore {
            class: OverlapClass::Disjoint,
            x,
            y,
            value: disjoint,
        });
    }
    for x in RECT_X.0 - 2..=RECT_X.0 + 1 {
        stores.push(GuestStore {
            class: OverlapClass::PartialOverlap,
            x,
            y: RECT_Y.0 + 1,
            value: 0x7a03,
        });
    }
    for x in RECT_X.0..=RECT_X.1 {
        stores.push(GuestStore {
            class: OverlapClass::Identical,
            x,
            y: RECT_Y.1,
            value: 0x7a05,
        });
    }
    stores
}

/// One guest CPU halfword store: the bytes land in RDRAM and the production
/// generated-C store hook notifies the renderer (deferred while the worker
/// owns the backend).
fn guest_store16(rdram: &mut [u8], x: u32, y: u32, value: u16) {
    let offset = FILL_TARGET_ADDR + pixel_offset(x, y) as u32;
    fn64_runtime::RdramViewMut::from_storage(rdram)
        .write_logical_bytes(RdramAddr::from_offset(offset), &value.to_be_bytes());
    crate::fn64_c_rdram_write(0x8000_0000 | u64::from(offset), 2, u64::from(value));
}

/// Two disjoint DMEM ranges submitted by one RSP program through COP0.
fn stage_members(members: &[Vec<u32>; 2]) {
    let mut program = Vec::new();
    with_host(|host| {
        let memory = host.device_fabric.rsp_memory_mut();
        for (index, (start, words)) in MEMBERS.into_iter().zip(members).enumerate() {
            let bytes = words_to_be_bytes(words);
            let end = u32::from(start) + bytes.len() as u32;
            if let Some(next) = MEMBERS.get(index + 1) {
                assert!(end <= u32::from(*next), "member {index} overruns the next");
            }
            memory
                .write_bytes(
                    fn64_runtime::RspMemAddr::from_parts(fn64_runtime::RspMemoryBank::Dmem, start),
                    &bytes,
                )
                .expect("DMEM command write must succeed");
            program.extend([addiu_zero(2, u32::from(start)), mtc0(2, 8)]);
            if index == 0 {
                program.extend([addiu_zero(3, 0b10), mtc0(3, 11)]);
            }
            program.extend([addiu_zero(4, end), mtc0(4, 9)]);
        }
        program.push(0x0000_000d);
        write_imem_program(memory, &program);
    });
}

struct OverlapObservation {
    pending: GuestDpc,
    poison: Vec<u8>,
    /// Guest-visible color image after the stores, with the worker finished,
    /// one cycle before the deadline.
    before_deadline: Vec<u8>,
    /// Guest-visible color image at the deadline.
    at_deadline: Vec<u8>,
    dp_at_deadline: bool,
    /// Image after one more guest store, made after retirement, inside the
    /// rectangle.
    after_post_retirement_store: Vec<u8>,
}

const POST_RETIREMENT_STORE: (u32, u32, u16) = (RECT_X.0 + 2, RECT_Y.0, 0x7a07);

fn run_overlap(stores: &[GuestStore]) -> OverlapObservation {
    let stores = stores.to_vec();
    on_fresh_emulation_thread(move || run_overlap_on_this_thread(&stores))
}

fn run_overlap_on_this_thread(stores: &[GuestStore]) -> OverlapObservation {
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    let poison = poison_fill_target(&mut rdram);
    let gate = register_gated_threaded_backend(rdram.len());
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    stage_members(&[
        overlap_member0_words(),
        one_load_block_then_full_sync_words(),
    ]);
    let parked = dispatch_and_park_gated_task(&mut rdram, &gate, SP_RSP_CYCLES);

    let pending = guest_dpc();
    for store in stores {
        guest_store16(&mut rdram, store.x, store.y, store.value);
    }
    gate.release.send(()).unwrap();
    wait_for_batch_body(&gate);
    crate::advance_virtual_time(parked.deadline - 1);
    assert!(crate::task_dispatch::async_lle_render_pending());
    let before_deadline = read_fill_target_logical(&rdram);

    crate::advance_virtual_time(parked.deadline);
    assert!(!crate::task_dispatch::async_lle_render_pending());
    let at_deadline = read_fill_target_logical(&rdram);
    let dp_at_deadline = dp_pending();
    let (x, y, value) = POST_RETIREMENT_STORE;
    guest_store16(&mut rdram, x, y, value);
    let after_post_retirement_store = read_fill_target_logical(&rdram);

    drop(gate);
    teardown();
    OverlapObservation {
        pending,
        poison,
        before_deadline,
        at_deadline,
        dp_at_deadline,
        after_post_retirement_store,
    }
}

fn halfword_at(image: &[u8], x: u32, y: u32) -> u16 {
    let offset = pixel_offset(x, y);
    u16::from_be_bytes([image[offset], image[offset + 1]])
}

/// Hand-derived post-join image under fn64's resolution: every declared
/// rectangle pixel carries the fill, every other pixel keeps its pre-join
/// guest-visible value.
fn rdp_wins_inside_rect(before_join: &[u8]) -> Vec<u8> {
    let mut expected = before_join.to_vec();
    for y in RECT_Y.0..=RECT_Y.1 {
        for x in RECT_X.0..=RECT_X.1 {
            let offset = pixel_offset(x, y);
            expected[offset..offset + 2]
                .copy_from_slice(&expected_fill_halfword(OVERLAP_FILL_COLOR, x).to_be_bytes());
        }
    }
    expected
}

#[test]
fn guest_stores_into_the_pending_color_image_resolve_at_the_retirement_deadline() {
    let stores = overlap_stores();
    for class in [
        OverlapClass::Disjoint,
        OverlapClass::PartialOverlap,
        OverlapClass::Identical,
    ] {
        assert!(stores.iter().any(|store| store.class == class));
    }
    for store in &stores {
        let inside = in_rect(store.x, store.y);
        match store.class {
            OverlapClass::Disjoint => assert!(!inside, "{store:?}"),
            OverlapClass::Identical => assert!(inside, "{store:?}"),
            OverlapClass::PartialOverlap => {}
        }
    }
    let partial: Vec<bool> = stores
        .iter()
        .filter(|store| store.class == OverlapClass::PartialOverlap)
        .map(|store| in_rect(store.x, store.y))
        .collect();
    assert!(partial.contains(&true) && partial.contains(&false));

    if xbus_batch_requested() {
        assert_batched_stores(&stores);
    } else {
        check_immediate(ImmediateCase::Stores(stores));
    }
}

fn assert_batched_stores(stores: &[GuestStore]) {
    let reference = run_overlap(&[]);
    let observed = run_overlap(stores);

    // Reference: the batch paints exactly the rectangle over the poison, so
    // every assertion below compares against a non-vacuous fill.
    assert_eq!(
        reference.at_deadline,
        rdp_wins_inside_rect(&reference.poison)
    );
    assert_ne!(reference.at_deadline, reference.poison);
    for y in RECT_Y.0..=RECT_Y.1 {
        for x in RECT_X.0..=RECT_X.1 {
            assert_ne!(
                halfword_at(&reference.poison, x, y),
                expected_fill_halfword(OVERLAP_FILL_COLOR, x),
                "poison must differ from the fill at ({x},{y})"
            );
        }
    }
    for store in stores {
        assert_ne!(
            store.value,
            expected_fill_halfword(OVERLAP_FILL_COLOR, store.x)
        );
        assert_ne!(
            store.value,
            halfword_at(&reference.poison, store.x, store.y)
        );
    }

    // The worker's output is invisible until the deadline even though it has
    // finished: the guest reads its own stores over the poison and no fill
    // byte.
    let mut expected_before = observed.poison.clone();
    for store in stores {
        let offset = pixel_offset(store.x, store.y);
        expected_before[offset..offset + 2].copy_from_slice(&store.value.to_be_bytes());
    }
    assert_eq!(observed.before_deadline, expected_before);
    assert_eq!(
        observed.pending.status & fn64_runtime::DPC_STATUS_CMD_BUSY,
        fn64_runtime::DPC_STATUS_CMD_BUSY,
        "CMD_BUSY stays set while the batch is outstanding"
    );

    assert_eq!(
        observed.at_deadline,
        rdp_wins_inside_rect(&observed.before_deadline),
        "post-retirement image"
    );
    for store in stores {
        let pixel = halfword_at(&observed.at_deadline, store.x, store.y);
        let fill = expected_fill_halfword(OVERLAP_FILL_COLOR, store.x);
        if in_rect(store.x, store.y) {
            assert_eq!(
                pixel, fill,
                "{store:?} overlaps a declared write; fn64 retires the RDP write at the \
                 deadline, after the store"
            );
        } else {
            assert_eq!(
                pixel, store.value,
                "{store:?} is outside every declared write range and must survive copyback"
            );
        }
    }

    // The bytes and the DP interrupt become guest-visible at the same guest
    // instant, so a guest that waits for DP (the documented synchronization)
    // cannot observe one without the other.
    assert!(observed.dp_at_deadline);

    // After retirement, a guest store wins over the retired fill.
    let (x, y, value) = POST_RETIREMENT_STORE;
    assert!(in_rect(x, y));
    let mut expected_post = observed.at_deadline.clone();
    let offset = pixel_offset(x, y);
    expected_post[offset..offset + 2].copy_from_slice(&value.to_be_bytes());
    assert_eq!(observed.after_post_retirement_store, expected_post);
}

#[cfg(feature = "recomp-rs")]
#[test]
fn cpu_rdram_store_into_parked_xbus_target_flushes_before_store_and_survives_retirement() {
    if !xbus_batch_requested() {
        return;
    }
    on_fresh_emulation_thread(|| {
        crate::load_rom(Vec::new());
        let mut rdram = rdram_with_texture_source();
        let _poison = poison_fill_target(&mut rdram);
        let gate = register_gated_threaded_backend(rdram.len());
        with_host(|host| {
            host.runtime_rdram = rdram.as_mut_ptr();
            host.runtime_rdram_len = rdram.len();
        });
        stage_members(&[
            overlap_member0_words(),
            one_load_block_then_full_sync_words(),
        ]);
        let parked = dispatch_and_park_gated_task(&mut rdram, &gate, SP_RSP_CYCLES);
        gate.release.send(()).unwrap();
        wait_for_batch_body(&gate);

        // Before retirement, a direct CPU store via `fn64_cpu_runtime::Rdram`
        // into the active fill rectangle must flush the pending RDP fill first,
        // land the CPU pixel on top, keep CMD_BUSY set until the deadline, and
        // preserve the CPU pixel once DpcRetire fires.
        let target_x = RECT_X.0;
        let target_y = RECT_Y.0;
        let target_offset = FILL_TARGET_ADDR + pixel_offset(target_x, target_y) as u32;
        let cpu_pixel: u16 = 0x7A09;
        {
            let mut cpu_mem = fn64_cpu_runtime::Rdram::new(&mut rdram);
            cpu_mem.store_h(0xFFFF_FFFF_A000_0000 | u64::from(target_offset), cpu_pixel as u32);
        }

        assert!(
            crate::task_dispatch::async_lle_render_pending(),
            "CPU coherence flush must keep DpcRetire parked until its modeled deadline"
        );
        assert_ne!(
            guest_dpc().status & fn64_runtime::DPC_STATUS_CMD_BUSY,
            0,
            "CMD_BUSY must remain set until DpcRetire"
        );
        assert!(!dp_pending(), "MI_INTR_DP must not fire early");

        let before_retire = read_fill_target_logical(&rdram);
        assert_eq!(
            halfword_at(&before_retire, target_x, target_y),
            cpu_pixel,
            "CPU pixel must survive the pre-store RDP flush"
        );
        assert_eq!(
            halfword_at(&before_retire, target_x + 1, target_y),
            expected_fill_halfword(OVERLAP_FILL_COLOR, target_x + 1),
            "adjacent untouched pixel in the fill rectangle must already hold the flushed RDP fill"
        );

        crate::advance_virtual_time(parked.deadline);
        assert!(!crate::task_dispatch::async_lle_render_pending());
        assert!(dp_pending(), "MI_INTR_DP must fire at the exact original deadline");
        assert_eq!(
            guest_dpc().status & fn64_runtime::DPC_STATUS_CMD_BUSY,
            0
        );
        let after_retire = read_fill_target_logical(&rdram);
        assert_eq!(
            halfword_at(&after_retire, target_x, target_y),
            cpu_pixel,
            "DpcRetire must not clobber the CPU pixel written after the pre-store flush"
        );
        assert_eq!(
            halfword_at(&after_retire, target_x + 1, target_y),
            expected_fill_halfword(OVERLAP_FILL_COLOR, target_x + 1)
        );
        drop(gate);
        teardown();
    });
}

#[cfg(feature = "recomp-rs")]
#[test]
fn cpu_rdram_store_into_later_overlapping_member_flushes_wire_order_prefix_and_preserves_newer_pixels()
{
    if !xbus_batch_requested() {
        return;
    }
    const MEMBER1_FILL_COLOR: u32 = 0x627a_1f35;
    on_fresh_emulation_thread(|| {
        crate::load_rom(Vec::new());
        let mut rdram = rdram_with_texture_source();
        let _poison = poison_fill_target(&mut rdram);
        let gate = register_gated_threaded_backend(rdram.len());
        with_host(|host| {
            host.runtime_rdram = rdram.as_mut_ptr();
            host.runtime_rdram_len = rdram.len();
        });
        // Member 0 fills x=4..=11, y=2..=4 in OVERLAP_FILL_COLOR.
        // Member 1 fills x=8..=15, y=2..=4 in MEMBER1_FILL_COLOR, then FullSync.
        let mut member1 = one_load_block_words();
        member1.extend(fill_cycle_other_mode());
        member1.extend(set_color_image_rgba16());
        member1.extend(set_fill_color(MEMBER1_FILL_COLOR));
        member1.extend(fill_rectangle(8, RECT_Y.0, 15, RECT_Y.1));
        member1.extend([0x2900_0000, 0]); // Sync_Full
        stage_members(&[overlap_member0_words(), member1]);

        let parked = dispatch_and_park_gated_task(&mut rdram, &gate, SP_RSP_CYCLES);
        gate.release.send(()).unwrap();
        wait_for_batch_body(&gate);

        // CPU stores a halfword at (15, 2), which overlaps ONLY member 1.
        // Wire-order prefix flush must commit member 0 BEFORE member 1 so
        // member 0 is not left queued to overwrite member 1 on x=8..=11 at DpcRetire.
        let cpu_pixel: u16 = 0x7A09;
        let cpu_offset = FILL_TARGET_ADDR + pixel_offset(15, 2) as u32;
        {
            let mut cpu_mem = fn64_cpu_runtime::Rdram::new(&mut rdram);
            cpu_mem.store_h(0xFFFF_FFFF_A000_0000 | u64::from(cpu_offset), cpu_pixel as u32);
        }

        assert!(crate::task_dispatch::async_lle_render_pending());
        assert!(!dp_pending());

        crate::advance_virtual_time(parked.deadline);
        assert!(!crate::task_dispatch::async_lle_render_pending());
        assert!(dp_pending());

        let after_retire = read_fill_target_logical(&rdram);
        assert_eq!(
            halfword_at(&after_retire, 15, 2),
            cpu_pixel,
            "CPU pixel at (15, 2) must survive retirement"
        );
        for y in RECT_Y.0..=RECT_Y.1 {
            for x in 4..8 {
                assert_eq!(
                    halfword_at(&after_retire, x, y),
                    expected_fill_halfword(OVERLAP_FILL_COLOR, x),
                    "member 0 pixel at ({x}, {y}) must be preserved"
                );
            }
            for x in 8..16 {
                if x == 15 && y == 2 {
                    continue;
                }
                assert_eq!(
                    halfword_at(&after_retire, x, y),
                    expected_fill_halfword(MEMBER1_FILL_COLOR, x),
                    "member 1 must win over member 0 at ({x}, {y}) after retirement"
                );
            }
        }
        drop(gate);
        teardown();
    });
}
