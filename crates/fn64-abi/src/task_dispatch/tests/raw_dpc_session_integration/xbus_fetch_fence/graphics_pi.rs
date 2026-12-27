//! End-to-end regression suite for #1132: per-target-run early graphics
//! publication versus streaming PI DMA, same-cycle ties, intra-member A->B->A
//! re-entry, worker-speed determinism, and LaterGraphics pull-in.
use super::*;
use fn64_render::{RdpRetirementPolicyId, RdpWorkModel, RdpWorkWalker, RawRdpScan};
use fn64_runtime::{InterruptSource, RdramView, RdramViewMut, ScheduledDeviceEventKind as Event};

const BLOCK: usize = 128;
const CART: usize = 0x110;
const OTHER: u32 = 0x4800;
const TAIL: u32 = 0x8000;
const TAIL_ROWS: u32 = 256;
const TAIL_BYTES: usize = (TAIL_ROWS * FILL_TARGET_WIDTH * 2) as usize;
const COLOR: u32 = 0x213c_4d59;
const COLOR2: u32 = 0x6a7b_8c9d;
const ISSUE: u64 = 156;
const FIRST: u64 = 2_369;
const LAST: u64 = 5_037;
const EARLY_PREFIX: u64 = 152;
const DP: u64 = 4_830;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Case {
    PiOnly,
    Early,
    Late,
    LateSameValue,
    Disjoint,
    FirstTied,
    LastTied,
}

fn fill_words(addr: u32, rows: u32, color: u32) -> Vec<u32> {
    let mut words = vec![word(0x2d, 0), (FILL_TARGET_WIDTH * 4) << 12 | (rows * 4)];
    words.extend(fill_cycle_other_mode());
    words.extend([set_color_image_rgba16()[0], addr]);
    words.extend(set_fill_color(color));
    words.extend(fill_rectangle(0, 0, FILL_TARGET_WIDTH - 1, rows - 1));
    words
}

fn members(case: Case) -> [Vec<u32>; 2] {
    let image = if case == Case::Disjoint {
        OTHER
    } else {
        FILL_TARGET_ADDR
    };
    let mut pair = [
        fill_words(image, FILL_TARGET_HEIGHT, COLOR),
        fill_words(TAIL, TAIL_ROWS, 0x7373_7373),
    ];
    if matches!(case, Case::Late | Case::LateSameValue | Case::FirstTied | Case::LastTied) {
        pair.swap(0, 1);
    }
    pair[0].extend([word(0x27, 0), 0]); // PipeSync before changing the target.
    pair[1].extend([word(FULL_SYNC, 0), 0]);
    pair
}

fn advance(at: u64) {
    crate::advance_virtual_time(at);
    assert_eq!(device_now(), at);
    assert_eq!(crate::sim_time(), at);
}

fn scheduled(kind: Event) -> u64 {
    with_host(|host| {
        let mut matching = host
            .device_fabric
            .scheduled_events()
            .filter(|e| e.kind == kind);
        let at = matching.next().expect("missing device event").at.get();
        assert!(matching.next().is_none());
        at
    })
}

fn hand_off_members(member_words: &[Vec<u32>; 2], len: usize, release_now: bool) -> (u64, GateHandles) {
    assert!(
        xbus_batch_requested(),
        "this test requires threaded task batching"
    );
    assert_eq!(
        crate::task_dispatch::rdp_retirement_policy(),
        RdpRetirementPolicyId::WorkV3
    );
    let start = device_now();
    let gate = register_gated_threaded_backend(len);
    stage_members(member_words);
    crate::pi::set_live_sp_pc(0);
    assert!(crate::pi::write_live_device_mmio(0xffff_ffff_a404_0010, 1));
    assert!(crate::task_dispatch::async_lle_render_pending());
    if release_now {
        gate.release.send(()).unwrap();
        wait_for_batch_body(&gate);
    }
    assert_eq!(device_now(), start);
    let sp = scheduled(Event::RawBreak) - start;
    assert!(!dp_pending());
    (sp, gate)
}

fn start_pi() {
    let start = device_now();
    for (reg, value) in [
        (0xa460_0000, FILL_TARGET_ADDR),
        (0xa460_0004, 0x1000_0000 + CART as u32),
        (0xa460_000c, FILL_TARGET_BYTES as u32 - 1),
    ] {
        assert!(crate::pi::write_live_device_mmio(reg, value));
    }
    assert_eq!(scheduled(Event::Pi), start + FIRST);
    with_host(|host| {
        let pi = host.device_fabric.evidence_snapshot().pending_pi.unwrap();
        let blocks = pi.blocks.expect("raw cartridge DMA must stream");
        assert_eq!(blocks.started_at.get(), start);
        assert_eq!(blocks.completes_at.get(), start + LAST);
        assert_eq!(blocks.landed, 0);
    });
}

fn check_pi(rdram: &[u8], landed: usize, expected: &[u8]) {
    assert_eq!(
        read_fill_target_logical(rdram).as_slice(),
        expected,
        "at {}",
        device_now()
    );
    with_host(|host| {
        let fabric = &mut host.device_fabric;
        let done = landed == FILL_TARGET_BYTES;
        assert_eq!(fabric.interrupt_pending(InterruptSource::Pi), done);
        let snapshot = fabric.evidence_snapshot();
        if done {
            assert_eq!(snapshot.guest.pi_status, 0);
            assert!(snapshot.pending_pi.is_none());
        } else {
            assert_eq!(snapshot.guest.pi_status, fn64_runtime::PI_STATUS_DMA_BUSY);
            assert_eq!(
                snapshot.pending_pi.unwrap().blocks.unwrap().landed as usize,
                landed
            );
        }
    });
}

fn check_tail(rdram: &[u8], byte: u8) {
    let mut bytes = vec![0; TAIL_BYTES];
    RdramView::from_storage(rdram).copy_logical_bytes(RdramAddr::from_offset(TAIL), &mut bytes);
    assert!(
        bytes.iter().all(|&b| b == byte),
        "unrelated target at {}",
        device_now()
    );
}

fn check_tie(at: u64, order: [Event; 2]) {
    let events = with_host(|host| {
        host.device_fabric
            .scheduled_events()
            .filter(|e| e.at.get() == at)
            .map(|e| e.kind)
            .collect::<Vec<_>>()
    });
    assert_eq!(events, order);
}

fn build_markers(image: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut markers = vec![0xa1; BLOCK];
    markers[2] = image[2]; // One equal lane cannot identify the writer.
    markers.extend([0xb2; BLOCK]);
    assert_eq!(
        markers[..BLOCK]
            .iter()
            .zip(image)
            .filter(|(a, b)| a != b)
            .count(),
        127
    );
    let mut source = vec![0; CART];
    source[..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
    source.extend_from_slice(&markers);
    (markers, source)
}

fn exercise(case: Case) -> Option<u64> {
    use Case::*;
    assert_eq!(FILL_TARGET_BYTES, 2 * BLOCK);
    let image = expected_whole_target_image(COLOR);
    let (markers, source) = build_markers(&image);
    crate::load_rom(source);
    let mut rdram = Vec::new();
    prepare_renderer_rdram(&mut rdram);
    let initial = if case == LateSameValue {
        image.clone()
    } else {
        vec![0; FILL_TARGET_BYTES]
    };
    RdramViewMut::from_storage(&mut rdram)
        .write_logical_bytes(RdramAddr::from_offset(FILL_TARGET_ADDR), &initial);

    let mid = [&markers[..BLOCK], &initial[BLOCK..]].concat();
    let early_mid = [&markers[..BLOCK], &image[BLOCK..]].concat();
    let split = [&image[..BLOCK], &markers[BLOCK..]].concat();

    assert_eq!(device_now(), 0);
    if case == LastTied {
        start_pi();
        advance(LAST - DP);
    }
    let sp = if case != PiOnly {
        let handoff_at = device_now();
        let (sp, _gate) = hand_off_members(&members(case), rdram.len(), true);
        assert!(sp + 1 < DP);
        assert_eq!(scheduled(Event::DpcRetire), handoff_at + DP);
        let pub_at = scheduled(Event::DpcPublish) - handoff_at;
        if matches!(case, Early | Disjoint) {
            assert_eq!(pub_at, EARLY_PREFIX);
        } else {
            assert!(pub_at > ISSUE + FIRST && pub_at < DP);
        }
        Some(sp)
    } else {
        None
    };

    let issue = match case {
        FirstTied => DP - FIRST,
        LastTied => 0,
        _ => ISSUE,
    };
    let deadline = if case == LastTied { LAST } else { DP };
    if case != LastTied {
        if case == Early {
            // Verify Run 0 is invisible at +151, lands at +152, and keeps the batch busy!
            advance(EARLY_PREFIX - 1);
            assert_eq!(read_fill_target_logical(&rdram), initial);
            assert!(crate::task_dispatch::async_lle_render_pending());
            advance(EARLY_PREFIX);
            assert_eq!(read_fill_target_logical(&rdram), image);
            check_tail(&rdram, 0);
            assert!(crate::task_dispatch::async_lle_render_pending());
            assert!(!dp_pending());
            assert_eq!(
                guest_dpc().status & fn64_runtime::DPC_STATUS_CMD_BUSY,
                fn64_runtime::DPC_STATUS_CMD_BUSY,
                "early run publication must not clear CMD_BUSY before DpcRetire"
            );
            with_host(|host| {
                assert!(
                    host.device_fabric.save_blocker().is_some(),
                    "fabric save_blocker must stay Busy after early publication until DpcRetire"
                );
            });
        }
        advance(issue);
        start_pi();
    }
    let before_first_pi = if case == Early { &image } else { &initial };
    check_pi(&rdram, 0, before_first_pi);
    advance(issue + FIRST - 1);
    check_pi(&rdram, 0, before_first_pi);
    check_tail(&rdram, if case == FirstTied { 0x73 } else { 0 });
    assert!(!dp_pending());

    if case == FirstTied {
        check_tie(deadline, [Event::DpcRetire, Event::Pi]);
    } else {
        advance(issue + FIRST);
        let after_first_pi = if case == Early { &early_mid } else { &mid };
        check_pi(&rdram, BLOCK, after_first_pi);
        assert_eq!(scheduled(Event::Pi), issue + LAST);
        advance(deadline - 1);
        check_pi(&rdram, BLOCK, after_first_pi);
        assert!(!dp_pending());
        // In Late/LateSameValue/LastTied, Run 0 (TAIL) has already published before DP!
        if matches!(case, Late | LateSameValue | LastTied) {
            check_tail(&rdram, 0x73);
        } else {
            check_tail(&rdram, 0);
        }
        if case == LastTied {
            check_tie(deadline, [Event::Pi, Event::DpcRetire]);
        }
    }

    assert_eq!(
        crate::task_dispatch::async_lle_render_pending(),
        case != PiOnly
    );
    advance(deadline);
    assert_eq!(dp_pending(), case != PiOnly);
    assert!(!crate::task_dispatch::async_lle_render_pending());
    check_tail(&rdram, if case == PiOnly { 0 } else { 0x73 });
    if case == Disjoint {
        let mut other = vec![0; FILL_TARGET_BYTES];
        RdramView::from_storage(&rdram)
            .copy_logical_bytes(RdramAddr::from_offset(OTHER), &mut other);
        assert_eq!(other, image);
    }

    if case != LastTied {
        let at_dp = match case {
            PiOnly | Disjoint => &mid,
            Early | FirstTied => &early_mid,
            Late | LateSameValue => &image,
            LastTied => unreachable!(),
        };
        check_pi(&rdram, BLOCK, at_dp);
        advance(issue + LAST - 1);
        check_pi(&rdram, BLOCK, at_dp);
        advance(issue + LAST);
    }

    let expected = match case {
        PiOnly | Early | Disjoint | FirstTied => &markers,
        Late | LateSameValue => &split,
        // LastTied: [Pi, DpcRetire] at LAST -> Pi finishes block 2 first, then
        // DpcRetire (Late fill) writes both blocks of FILL_TARGET_ADDR on top!
        LastTied => &image,
    };
    check_pi(&rdram, FILL_TARGET_BYTES, expected);
    assert_eq!(dp_pending(), case != PiOnly);
    assert!(with_host(|host| host
        .device_fabric
        .next_deadline()
        .is_none()));
    teardown();
    sp
}

#[test]
fn per_run_publication_orders_early_vs_late_fills_against_pi_dma_and_ties() {
    use Case::*;
    let run = |case| on_fresh_emulation_thread(move || exercise(case));
    assert_eq!(run(PiOnly), None);
    let sp = run(Early).unwrap();
    for case in [Late, LateSameValue, Disjoint, FirstTied, LastTied] {
        assert_eq!(run(case), Some(sp));
    }
}

#[test]
fn early_publish_same_cycle_ties_follow_queue_order_in_both_directions() {
    // 1. [Pi, DpcPublish] at exact same cycle: PI starts at 0 (block 1 at FIRST=2369),
    //    Early batch handed off at FIRST - EARLY_PREFIX -> DpcPublish at 2369 with higher token.
    //    PI writes first, Run 0 overwrites block 1 -> F/B (127 diff bytes).
    on_fresh_emulation_thread(|| {
        let image = expected_whole_target_image(COLOR);
        let (markers, source) = build_markers(&image);
        crate::load_rom(source);
        let mut rdram = Vec::new();
        prepare_renderer_rdram(&mut rdram);
        RdramViewMut::from_storage(&mut rdram).write_logical_bytes(
            RdramAddr::from_offset(FILL_TARGET_ADDR),
            &vec![0; FILL_TARGET_BYTES],
        );

        start_pi();
        advance(FIRST - EARLY_PREFIX);
        let (_, _gate) = hand_off_members(&members(Case::Early), rdram.len(), true);
        check_tie(FIRST, [Event::Pi, Event::DpcPublish]);
        advance(FIRST);
        // PI wrote block 1 first, then DpcPublish overwrote both blocks with `image`.
        assert_eq!(read_fill_target_logical(&rdram), image);
        advance(LAST);
        let expected = [&image[..BLOCK], &markers[BLOCK..]].concat();
        check_pi(&rdram, FILL_TARGET_BYTES, &expected);
        advance(FIRST - EARLY_PREFIX + DP);
        assert!(dp_pending());
        check_pi(&rdram, FILL_TARGET_BYTES, &expected);
        teardown();
    });

    // 2. [DpcPublish, Pi] at exact same cycle: make Run 0 big enough that its prefix > FIRST
    //    (e.g. fill FILL_TARGET_ADDR plus a second fill on the SAME target before switching to TAIL).
    on_fresh_emulation_thread(|| {
        let image = expected_whole_target_image(COLOR);
        let (markers, source) = build_markers(&image);
        crate::load_rom(source);
        let mut rdram = Vec::new();
        prepare_renderer_rdram(&mut rdram);
        RdramViewMut::from_storage(&mut rdram).write_logical_bytes(
            RdramAddr::from_offset(FILL_TARGET_ADDR),
            &vec![0; FILL_TARGET_BYTES],
        );

        // Repeat 20 fills on FILL_TARGET_ADDR in Run 0 so prefix_cycles > FIRST (2369).
        let mut m0 = fill_words(FILL_TARGET_ADDR, FILL_TARGET_HEIGHT, COLOR);
        for _ in 0..19 {
            m0.extend(fill_rectangle(0, 0, FILL_TARGET_WIDTH - 1, FILL_TARGET_HEIGHT - 1));
        }
        m0.extend([word(0x27, 0), 0]);
        let mut m1 = fill_words(TAIL, TAIL_ROWS, 0x7373_7373);
        m1.extend([word(FULL_SYNC, 0), 0]);

        let RawRdpScan::Complete(w0) = RdpWorkWalker::new().walk(&m0).unwrap() else {
            panic!();
        };
        let pub_at = RdpWorkModel::WORK_V3.terms(&w0).cpu_cycles().get();
        // PipeSync at the end of m0 is after the last draw; read actual scheduled DpcPublish.
        let (_, _gate) = hand_off_members(&[m0, m1], rdram.len(), true);
        let exact_pub = scheduled(Event::DpcPublish);
        assert!(exact_pub <= pub_at && exact_pub > FIRST);
        let dp_at = scheduled(Event::DpcRetire);
        advance(exact_pub - FIRST);
        start_pi();
        check_tie(exact_pub, [Event::DpcPublish, Event::Pi]);
        advance(exact_pub);
        // DpcPublish wrote `image` first, then PI block 1 overwrote block 1 -> A/F.
        let expected_mid = [&markers[..BLOCK], &image[BLOCK..]].concat();
        check_pi(&rdram, BLOCK, &expected_mid);
        let pi_end = exact_pub - FIRST + LAST;
        assert!(pi_end < dp_at);
        advance(pi_end);
        check_pi(&rdram, FILL_TARGET_BYTES, &markers);
        advance(dp_at);
        check_pi(&rdram, FILL_TARGET_BYTES, &markers);
        teardown();
    });
}

#[test]
fn intra_member_aba_reentry_preserves_intervening_pi_outside_final_rect_and_invalidates_stale_resident()
{
    on_fresh_emulation_thread(|| {
        let image1 = expected_whole_target_image(COLOR);
        let image2 = expected_whole_target_image(COLOR2);
        let (markers, source) = build_markers(&image1);
        crate::load_rom(source);
        let mut rdram = Vec::new();
        prepare_renderer_rdram(&mut rdram);
        RdramViewMut::from_storage(&mut rdram).write_logical_bytes(
            RdramAddr::from_offset(FILL_TARGET_ADDR),
            &vec![0; FILL_TARGET_BYTES],
        );

        // Single-member batch:
        // Run 0: whole FILL_TARGET_ADDR with COLOR (rows 0..8)
        // Run 1: TAIL with 0x73 (rows 0..256)
        // Run 2: bottom half of FILL_TARGET_ADDR (rows 4..8, bytes 128..256) with COLOR2 + FullSync
        let mut single = fill_words(FILL_TARGET_ADDR, FILL_TARGET_HEIGHT, COLOR);
        single.extend([word(0x27, 0), 0]);
        single.extend(fill_words(TAIL, TAIL_ROWS, 0x7373_7373));
        single.extend([word(0x27, 0), 0]);
        single.extend([
            word(0x2d, 0),
            (FILL_TARGET_WIDTH * 4) << 12 | (FILL_TARGET_HEIGHT * 4),
        ]);
        single.extend(fill_cycle_other_mode());
        single.extend([set_color_image_rgba16()[0], FILL_TARGET_ADDR]);
        single.extend(set_fill_color(COLOR2));
        single.extend(fill_rectangle(0, 4, FILL_TARGET_WIDTH - 1, FILL_TARGET_HEIGHT - 1));
        single.extend([word(FULL_SYNC, 0), 0]);

        // Stage as member 0 = `single`, member 1 = single NoOp (DMEM range helper takes 2 members).
        let (_, gate) = hand_off_members(&[single, vec![word(0, 0), 0]], rdram.len(), true);
        let pubs: Vec<u64> = with_host(|host| {
            host.device_fabric
                .scheduled_events()
                .filter(|e| e.kind == Event::DpcPublish)
                .map(|e| e.at.get())
                .collect()
        });
        assert_eq!(pubs.len(), 2, "A -> B -> A must schedule 2 early DpcPublish events");
        let dp_at = scheduled(Event::DpcRetire);
        assert!(pubs[0] < ISSUE + FIRST && ISSUE + FIRST < pubs[1] && pubs[1] < dp_at);

        // Run 0 lands COLOR across all 256 bytes at pubs[0].
        advance(pubs[0]);
        assert_eq!(read_fill_target_logical(&rdram), image1);
        assert!(crate::task_dispatch::async_lle_render_pending());

        // Start PI at ISSUE: block 1 lands into bytes [0, 128) (top half) BEFORE pubs[1] & dp_at!
        advance(ISSUE);
        start_pi();
        advance(ISSUE + FIRST);
        let after_pi1 = [&markers[..BLOCK], &image1[BLOCK..]].concat();
        check_pi(&rdram, BLOCK, &after_pi1);

        // Run 1 lands TAIL at pubs[1] without touching FILL_TARGET_ADDR.
        advance(pubs[1]);
        check_tail(&rdram, 0x73);
        check_pi(&rdram, BLOCK, &after_pi1);

        // Run 2 lands ONLY bottom half [128, 256) with COLOR2 at dp_at!
        // Top half [0, 128) MUST KEEP PI's markers (Run 0 is never replayed)!
        advance(dp_at);
        let expected_at_dp = [&markers[..BLOCK], &image2[BLOCK..]].concat();
        check_pi(&rdram, BLOCK, &expected_at_dp);
        assert!(dp_pending());
        assert!(!crate::task_dispatch::async_lle_render_pending());

        // Finish PI block 2 at ISSUE + LAST -> full PI markers.
        advance(ISSUE + LAST);
        check_pi(&rdram, FILL_TARGET_BYTES, &markers);

        // Stale resident invalidation check: issue a 1-cycle blended draw over
        // row 0 pixels (0..2) inside the PI-overwritten block [0, 128) with
        // FORCE_BL | IM_RD and Prim alpha = 0 (out = 0 * In + 1 * Mem).
        // With invalidation, WgpuBackend re-seeds from live RDRAM (PI markers
        // 0xa1a1 -> RGBA5551 R20 G6 B16 A1). Without invalidation, WgpuBackend
        // reads its stale pre-PI resident (COLOR 0x213c -> RGB 4,4,30) and clobbers [0, 4).
        let mut next = vec![
            word(0x2d, 0),
            (FILL_TARGET_WIDTH * 4) << 12 | (FILL_TARGET_HEIGHT * 4),
            // SetOtherModes: 1-cycle (high = 0), blender P=Comb A=Comb M=Mem B=1-A
            // + AA_EN | IM_RD | CVG_DST_WRAP | CLR_ON_CVG | FORCE_BL.
            word(0x2f, 0),
            0x0050_41c8,
            // SetCombine: flat PRIMITIVE color and alpha.
            word(0x3c, 0x00ff_ffff),
            0xfffd_f6db,
            // SetPrimColor: alpha = 0 -> blender preserves destination memory RGB.
            word(0x3a, 0),
            0x0000_0000,
            set_color_image_rgba16()[0],
            FILL_TARGET_ADDR,
        ];
        // 1-cycle FillRectangle: lower-right is exclusive (2x1 pixels -> bytes [0, 4)).
        next.extend(fill_rectangle(0, 0, 2, 1));
        next.extend([word(FULL_SYNC, 0), 0]);
        with_host(|host| host.device_fabric.clear_interrupt(InterruptSource::Dp));
        let _ = gate.entered.try_recv();
        stage_members(&[next, vec![word(0, 0), 0]]);
        crate::pi::set_live_sp_pc(0);
        assert!(crate::pi::write_live_device_mmio(0xffff_ffff_a404_0010, 1));
        gate.release.send(()).unwrap();
        wait_for_batch_body(&gate);
        let next_dp = scheduled(Event::DpcRetire);
        advance(next_dp);
        let final_bytes = read_fill_target_logical(&rdram);
        let blended_pixel0 = u16::from_be_bytes([final_bytes[0], final_bytes[1]]);
        let pi_pixel0 = u16::from_be_bytes([markers[0], markers[1]]);
        let stale_pixel0 = u16::from_be_bytes([image1[0], image1[1]]);
        assert_ne!(pi_pixel0 >> 1, stale_pixel0 >> 1);
        assert_eq!(
            blended_pixel0 >> 1,
            pi_pixel0 >> 1,
            "blended follow-up draw over [0, 4) must sample re-seeded PI bytes ({pi_pixel0:#06x}), \
             not stale pre-PI resident ({stale_pixel0:#06x}); got {blended_pixel0:#06x}"
        );
        assert_eq!(
            &final_bytes[4..BLOCK],
            &markers[4..BLOCK],
            "untouched PI bytes in [4, 128) must survive"
        );
        teardown();
    });
}

#[test]
fn early_publication_is_deterministic_across_fast_and_slow_workers() {
    let run_with_worker = |release_before_advance: bool| {
        on_fresh_emulation_thread(move || {
            let image = expected_whole_target_image(COLOR);
            let (markers, source) = build_markers(&image);
            crate::load_rom(source);
            let mut rdram = Vec::new();
            prepare_renderer_rdram(&mut rdram);
            RdramViewMut::from_storage(&mut rdram).write_logical_bytes(
                RdramAddr::from_offset(FILL_TARGET_ADDR),
                &vec![0; FILL_TARGET_BYTES],
            );

            let (_, gate) = hand_off_members(&members(Case::Early), rdram.len(), release_before_advance);
            let releaser = (!release_before_advance).then(|| {
                let release = gate.release;
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(15));
                    release.send(()).unwrap();
                })
            });

            advance(EARLY_PREFIX);
            let at_early = read_fill_target_logical(&rdram);
            if let Some(handle) = releaser {
                handle.join().unwrap();
            }
            advance(ISSUE);
            start_pi();
            advance(DP);
            let at_dp = read_fill_target_logical(&rdram);
            advance(ISSUE + LAST);
            let at_end = read_fill_target_logical(&rdram);
            assert_eq!(at_end, markers);
            teardown();
            (at_early, at_dp, at_end)
        })
    };

    let fast = run_with_worker(true);
    let slow = run_with_worker(false);
    assert_eq!(fast, slow, "worker speed must never alter guest-visible RDRAM");
}

#[test]
fn later_graphics_pull_in_after_early_publish_commits_remaining_runs_without_replaying_early_run() {
    on_fresh_emulation_thread(|| {
        let image = expected_whole_target_image(COLOR);
        let (markers, source) = build_markers(&image);
        crate::load_rom(source);
        let mut rdram = Vec::new();
        prepare_renderer_rdram(&mut rdram);
        RdramViewMut::from_storage(&mut rdram).write_logical_bytes(
            RdramAddr::from_offset(FILL_TARGET_ADDR),
            &vec![0; FILL_TARGET_BYTES],
        );

        let (_, _gate) = hand_off_members(&members(Case::Early), rdram.len(), true);
        advance(EARLY_PREFIX);
        assert_eq!(read_fill_target_logical(&rdram), image);

        advance(ISSUE);
        start_pi();
        advance(ISSUE + FIRST);
        let expected_mid = [&markers[..BLOCK], &image[BLOCK..]].concat();
        check_pi(&rdram, BLOCK, &expected_mid);

        // Pull in the retirement early at ISSUE + FIRST + 100 (well before DP = 4830).
        let pull_at = ISSUE + FIRST + 100;
        advance(pull_at);
        crate::task_dispatch::join_async_lle_render_task(
            crate::RenderBatchJoinCause::LaterGraphics,
        );
        // TAIL landed immediately, FILL_TARGET_ADDR did NOT replay Run 0, and DP retires at pull_at + 1.
        check_tail(&rdram, 0x73);
        check_pi(&rdram, BLOCK, &expected_mid);
        assert_eq!(scheduled(Event::DpcRetire), pull_at + 1);
        advance(pull_at + 1);
        assert!(dp_pending());
        check_pi(&rdram, BLOCK, &expected_mid);

        advance(ISSUE + LAST);
        check_pi(&rdram, FILL_TARGET_BYTES, &markers);
        teardown();
    });
}
