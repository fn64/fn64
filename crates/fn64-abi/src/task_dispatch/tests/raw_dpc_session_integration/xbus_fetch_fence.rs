//! Forced-interleaving oracle for the XBUS DMEM command-fetch fence and the
//! `FN64_EXPERIMENT_EARLY_DMA_IDLE` experiment.
//!
//! The threaded raw-DPC path hands an RSP task's coalesced DPC runs to the
//! `fn64-rdp` worker as immutable owned command words. The default arm keeps
//! `DPC_STATUS_DMA_BUSY` set until the emulation thread joins the worker, so a
//! following RSP boot (`rspboot_waits_for_live_dmem_dpc`) forces that join.
//! The experiment clears DMA_BUSY at handoff instead.
//!
//! Every interleaving here is forced, not timed: the real `WgpuBackend` runs
//! on the real worker but blocks inside `execute_raw_dpc_task_batch` until the
//! test releases it (`audio_priority_join::GatedRawDpcBackend`). Guest time
//! moves only through `advance_virtual_time`. No assertion depends on host
//! wall time, so host load cannot change any result.
//!
//! The fixture is the proven two-member XBUS batch (`start_gated_batch`):
//! member 0 at DMEM `0x100..0x120` (TMEM load), member 1 at `0x200..0x228`
//! (TMEM load + FullSync).

use super::audio_priority_join::{
    register_gated_threaded_backend, start_gated_batch, GateHandles, PUBLISHED_TMEM_LEN,
};
use super::*;

const GATE: &str = "FN64_EXPERIMENT_EARLY_DMA_IDLE";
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

#[derive(Clone, Copy)]
enum PendingGuestWrites {
    None,
    /// A later RSP task's boot overwrites both members' DMEM command words,
    /// and a later writer replaces the texture source the batch loads.
    OverwriteCommandsAndTextureSource,
}

struct ArmObservation {
    pending: GuestDpc,
    rspboot_waits: bool,
    joined: GuestDpc,
    join_at: u64,
    dp_deadline: u64,
    tmem: Vec<Vec<Option<u8>>>,
}

/// `GATE` is process-global and `cargo test` runs this module's tests on
/// parallel threads of one process; each arm holds this for its whole
/// lifetime so a sibling arm cannot flip the gate between handoff and join.
static ARM_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn lock_arm() -> std::sync::MutexGuard<'static, ()> {
    ARM_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn run_arm(early: bool, writes: PendingGuestWrites, delay_before_join: u64) -> ArmObservation {
    let _arm = lock_arm();
    crate::load_rom(Vec::new());
    if early {
        unsafe { std::env::set_var(GATE, "1") };
    } else {
        unsafe { std::env::remove_var(GATE) };
    }
    let mut rdram = rdram_with_texture_source();
    let gate: GateHandles = register_gated_threaded_backend(rdram.len());
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    start_gated_batch(&mut rdram, &gate);

    // The worker provably holds the batch here.
    let pending = guest_dpc();
    let rspboot_waits = rspboot_waits_for_live_dmem_dpc(pending.status);
    assert!(
        with_host(|host| host.device_fabric.next_deadline()).is_none(),
        "no DP completion may be scheduled while the worker still owns the batch"
    );
    assert!(!with_host(|host| host
        .device_fabric
        .interrupt_pending(fn64_runtime::InterruptSource::Dp)));

    if let PendingGuestWrites::OverwriteCommandsAndTextureSource = writes {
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
        let mut view = fn64_runtime::RdramViewMut::from_storage(&mut rdram);
        for offset in 0..u32::from(PUBLISHED_TMEM_LEN) {
            view.write_u8(RdramAddr::from_offset(TEXTURE_SOURCE_ADDR + offset), 0xa5);
        }
    }

    // DP is scheduled on the device clock. `load_rom` resets that clock but
    // not the executor's, so a second arm in one process must not mix them.
    let device_now = || with_host(|host| host.device_fabric.snapshot().now.get());
    if delay_before_join != 0 {
        crate::advance_virtual_time(device_now() + delay_before_join);
    }
    let join_at = device_now();
    gate.release.send(()).unwrap();
    advance_async_lle_render_task(crate::RenderBatchJoinCause::LaterGraphics);
    assert!(!crate::task_dispatch::async_lle_render_pending());
    let joined = guest_dpc();
    let dp_deadline = with_host(|host| host.device_fabric.next_deadline())
        .expect("the joined FullSync member must schedule DP")
        .get();
    let tmem = gate.published_tmem.lock().unwrap().clone();
    drop(gate);
    teardown();
    unsafe { std::env::remove_var(GATE) };
    ArmObservation {
        pending,
        rspboot_waits,
        joined,
        join_at,
        dp_deadline,
        tmem,
    }
}

/// While a DMEM-sourced transaction is pending, a cleared DMA_BUSY claims the
/// command fetch has finished. The *RSP Programmer's Guide* "RDP command
/// buffer operation" (p. 100) has command DMA advance CURRENT eight bytes per
/// transfer until it reaches END, and `docs/RDP-SILICON-VECTORS.md` separates
/// that ingestion progress from FullSync retirement. A finished fetch with
/// CURRENT still at START is therefore a state no guest can reconcile: CMD_BUSY
/// says execution continues, DMA_BUSY says ingestion ended, CURRENT says
/// nothing was ingested.
fn assert_fetch_state_is_self_consistent(dpc: GuestDpc, arm: &str) {
    let pending = dpc.status & fn64_runtime::DPC_STATUS_CMD_BUSY != 0;
    let fetch_done = dpc.status & fn64_runtime::DPC_STATUS_DMA_BUSY == 0;
    if pending && fetch_done {
        assert_eq!(
            dpc.current, dpc.end,
            "{arm}: DMA_BUSY is clear while CMD_BUSY is set, but CURRENT {:#x} has not reached \
             END {:#x}: {dpc:x?}",
            dpc.current, dpc.end
        );
    }
}

#[test]
fn both_fence_arms_expose_a_self_consistent_fetch_state_while_the_worker_owns_the_batch() {
    let default = run_arm(false, PendingGuestWrites::None, 0);
    let early = run_arm(true, PendingGuestWrites::None, 0);

    // Both arms expose only member 0 while pending; the RSP program's later
    // member-1 START/END writes are not guest-visible until the join.
    for (arm, observation) in [("default", &default), ("early", &early)] {
        assert_eq!(
            (observation.pending.start, observation.pending.end),
            MEMBER0,
            "{arm}"
        );
        assert_ne!(
            observation.pending.status & fn64_runtime::DPC_STATUS_XBUS_DMEM_DMA,
            0,
            "{arm}"
        );
        assert_fetch_state_is_self_consistent(observation.pending, arm);
    }
    assert_eq!(
        default.pending.status & DPC_BUSY_BITS,
        DPC_BUSY_BITS,
        "the default arm keeps the fetch fence until the join"
    );
    assert_eq!(default.pending.current, MEMBER0.0);
    assert!(default.rspboot_waits);

    // The experiment differs from the default only in fetch completion.
    assert_eq!(
        early.pending.status,
        default.pending.status & !fn64_runtime::DPC_STATUS_DMA_BUSY
    );
    assert_eq!(early.pending.current, MEMBER0.1);
    assert!(!early.rspboot_waits);

    // After the join the arms are indistinguishable.
    for observation in [&default, &early] {
        assert_eq!(
            observation.joined,
            GuestDpc {
                start: MEMBER1.0,
                end: MEMBER1.1,
                current: MEMBER1.1,
                status: observation.joined.status & !DPC_BUSY_BITS,
            }
        );
        assert_ne!(
            observation.joined.status & fn64_runtime::DPC_STATUS_XBUS_DMEM_DMA,
            0
        );
    }
    assert_eq!(default.joined, early.joined);
    assert_eq!(default.tmem, early.tmem);
}

/// The DMEM-dependency join is not needed for render correctness: guest
/// overwrites of both members' DMEM command words and of the RDRAM texture
/// source, made after handoff and before the join, cannot reach the worker's
/// owned inputs.
#[test]
fn guest_overwrites_after_fetch_handoff_cannot_change_the_rendered_batch() {
    let reference = run_arm(false, PendingGuestWrites::None, 0);
    let early_overwritten = run_arm(
        true,
        PendingGuestWrites::OverwriteCommandsAndTextureSource,
        0,
    );
    let default_overwritten = run_arm(
        false,
        PendingGuestWrites::OverwriteCommandsAndTextureSource,
        0,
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
    assert_eq!(early_overwritten.tmem, reference.tmem);
    assert_eq!(default_overwritten.tmem, reference.tmem);
    assert_eq!(early_overwritten.joined, reference.joined);
}

/// FullSync is still scheduled at the emulated instant of the join, in both
/// arms. Guest DP-completion time is therefore a function of where the join
/// lands, not of when fetch completed. Removing the DMEM-dependency join
/// (the experiment) moves FullSync later in guest time whenever the next
/// forced join is later.
#[test]
fn full_sync_follows_the_join_instant_not_the_fetch_handoff_in_both_arms() {
    const DELAY: u64 = 40_000;
    let mut latencies = Vec::new();
    for early in [false, true] {
        let immediate = run_arm(early, PendingGuestWrites::None, 0);
        let delayed = run_arm(early, PendingGuestWrites::None, DELAY);
        assert_eq!(delayed.join_at - immediate.join_at, DELAY);
        assert_eq!(
            delayed.dp_deadline - immediate.dp_deadline,
            DELAY,
            "early={early}: the DP deadline must move exactly with the join"
        );
        assert_eq!(
            delayed.dp_deadline - delayed.join_at,
            immediate.dp_deadline - immediate.join_at
        );
        assert_eq!(delayed.tmem, immediate.tmem);
        latencies.push(immediate.dp_deadline - immediate.join_at);
    }
    assert_eq!(latencies[0], latencies[1]);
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
// one fn64 picks and that both fence arms pick the same one. A store outside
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

/// `start_gated_batch` generalized to caller-chosen member command lists,
/// placed at `MEMBERS` in DMEM and submitted by one RSP program through COP0
/// so they coalesce into one transactional task batch.
fn start_gated_members(rdram: &mut [u8], gate: &GateHandles, members: [Vec<u32>; 2]) {
    let mut program = Vec::new();
    with_host(|host| {
        let memory = host.device_fabric.rsp_memory_mut();
        for (index, (start, words)) in MEMBERS.into_iter().zip(&members).enumerate() {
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
        let bytes: Vec<u8> = program.iter().copied().flat_map(u32::to_be_bytes).collect();
        memory
            .write_bytes(
                fn64_runtime::RspMemAddr::from_parts(fn64_runtime::RspMemoryBank::Imem, 0),
                &bytes,
            )
            .expect("IMEM program write must succeed");
    });
    let task_addr = RdramAddr::from_offset(0);
    install_running_task_lineage(task_addr, RspTaskAdmissionGeneration::first());
    let mut result = unsafe {
        dispatch_lle_task(
            rdram.as_mut_ptr(),
            Some(task_addr),
            false,
            None,
            None,
            None,
            None,
        )
    };
    let pending = result
        .pending_raw_dpc_task_batch
        .take()
        .expect("the threaded backend must return an owned pending batch");
    ASYNC_LLE_RENDER_CONTINUATION.with(|cell| {
        assert!(cell.borrow().is_none());
        cell.replace(Some(pending));
    });
    gate.entered
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("the gated raw-DPC worker must enter its batch");
    assert!(crate::task_dispatch::async_lle_render_pending());
}

struct OverlapObservation {
    pending: GuestDpc,
    rspboot_waits: bool,
    poison: Vec<u8>,
    /// Guest-visible color image after the stores, before the join.
    before_join: Vec<u8>,
    /// Guest-visible color image immediately after the join.
    after_join: Vec<u8>,
    join_at: u64,
    dp_deadline: u64,
    dp_pending_at_copyback: bool,
    /// Image after one more guest store, made after the join, inside the
    /// rectangle.
    after_post_join_store: Vec<u8>,
}

const POST_JOIN_STORE: (u32, u32, u16) = (RECT_X.0 + 2, RECT_Y.0, 0x7a07);

fn run_overlap_arm(early: bool, stores: &[GuestStore]) -> OverlapObservation {
    let _arm = lock_arm();
    crate::load_rom(Vec::new());
    if early {
        unsafe { std::env::set_var(GATE, "1") };
    } else {
        unsafe { std::env::remove_var(GATE) };
    }
    let mut rdram = rdram_with_texture_source();
    let poison = poison_fill_target(&mut rdram);
    let gate = register_gated_threaded_backend(rdram.len());
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    start_gated_members(
        &mut rdram,
        &gate,
        [
            overlap_member0_words(),
            one_load_block_then_full_sync_words(),
        ],
    );

    let pending = guest_dpc();
    let rspboot_waits = rspboot_waits_for_live_dmem_dpc(pending.status);
    assert!(with_host(|host| host.device_fabric.next_deadline()).is_none());
    for store in stores {
        guest_store16(&mut rdram, store.x, store.y, store.value);
    }
    let before_join = read_fill_target_logical(&rdram);

    let join_at = with_host(|host| host.device_fabric.snapshot().now.get());
    gate.release.send(()).unwrap();
    advance_async_lle_render_task(crate::RenderBatchJoinCause::LaterGraphics);
    assert!(!crate::task_dispatch::async_lle_render_pending());
    let after_join = read_fill_target_logical(&rdram);
    let dp_pending_at_copyback = with_host(|host| {
        host.device_fabric
            .interrupt_pending(fn64_runtime::InterruptSource::Dp)
    });
    let dp_deadline = with_host(|host| host.device_fabric.next_deadline())
        .expect("the joined FullSync member must schedule DP")
        .get();
    let (x, y, value) = POST_JOIN_STORE;
    guest_store16(&mut rdram, x, y, value);
    let after_post_join_store = read_fill_target_logical(&rdram);

    drop(gate);
    teardown();
    unsafe { std::env::remove_var(GATE) };
    OverlapObservation {
        pending,
        rspboot_waits,
        poison,
        before_join,
        after_join,
        join_at,
        dp_deadline,
        dp_pending_at_copyback,
        after_post_join_store,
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
fn guest_stores_into_the_pending_color_image_resolve_identically_in_both_fence_arms() {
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

    let reference = run_overlap_arm(false, &[]);
    let default = run_overlap_arm(false, &stores);
    let early = run_overlap_arm(true, &stores);

    // Reference: the batch paints exactly the rectangle over the poison, so
    // every assertion below compares against a non-vacuous fill.
    assert_eq!(
        reference.after_join,
        rdp_wins_inside_rect(&reference.poison)
    );
    assert_ne!(reference.after_join, reference.poison);
    for y in RECT_Y.0..=RECT_Y.1 {
        for x in RECT_X.0..=RECT_X.1 {
            assert_ne!(
                halfword_at(&reference.poison, x, y),
                expected_fill_halfword(OVERLAP_FILL_COLOR, x),
                "poison must differ from the fill at ({x},{y})"
            );
        }
    }
    for store in &stores {
        assert_ne!(
            store.value,
            expected_fill_halfword(OVERLAP_FILL_COLOR, store.x)
        );
        assert_ne!(
            store.value,
            halfword_at(&reference.poison, store.x, store.y)
        );
    }

    for (arm, observation) in [("default", &default), ("early", &early)] {
        // The worker's output is invisible until the join, in both arms:
        // the guest reads its own stores over the poison and no fill byte.
        let mut expected_before = observation.poison.clone();
        for store in &stores {
            let offset = pixel_offset(store.x, store.y);
            expected_before[offset..offset + 2].copy_from_slice(&store.value.to_be_bytes());
        }
        assert_eq!(observation.before_join, expected_before, "{arm}");
        assert_eq!(
            observation.pending.status & fn64_runtime::DPC_STATUS_CMD_BUSY,
            fn64_runtime::DPC_STATUS_CMD_BUSY,
            "{arm}: CMD_BUSY stays set while the worker owns the batch"
        );

        assert_eq!(
            observation.after_join,
            rdp_wins_inside_rect(&observation.before_join),
            "{arm}: post-join image"
        );
        for store in &stores {
            let observed = halfword_at(&observation.after_join, store.x, store.y);
            let fill = expected_fill_halfword(OVERLAP_FILL_COLOR, store.x);
            if in_rect(store.x, store.y) {
                assert_eq!(
                    observed, fill,
                    "{arm}: {store:?} overlaps a declared write; fn64 retires the RDP write \
                     at the join, after the store"
                );
            } else {
                assert_eq!(
                    observed, store.value,
                    "{arm}: {store:?} is outside every declared write range and must survive \
                     copyback"
                );
            }
        }

        // DP completion is not guest-visible at the copyback instant, so a
        // guest that waits for it (the documented synchronization) cannot
        // have stored before the bytes landed.
        assert!(!observation.dp_pending_at_copyback, "{arm}");
        assert!(observation.dp_deadline >= observation.join_at, "{arm}");

        // After the join, a guest store wins over the retired fill.
        let (x, y, value) = POST_JOIN_STORE;
        assert!(in_rect(x, y));
        let mut expected_post = observation.after_join.clone();
        let offset = pixel_offset(x, y);
        expected_post[offset..offset + 2].copy_from_slice(&value.to_be_bytes());
        assert_eq!(observation.after_post_join_store, expected_post, "{arm}");
    }

    // The arms differ only in whether the RSP must wait for the join.
    assert!(default.rspboot_waits);
    assert!(!early.rspboot_waits);
    assert_eq!(default.before_join, early.before_join);
    assert_eq!(default.after_join, early.after_join);
    assert_eq!(
        default.dp_deadline - default.join_at,
        early.dp_deadline - early.join_at
    );
}
