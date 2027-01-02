use super::*;
use fn64_runtime::{RspMemAddr, RspMemoryBank};
use RspRdpObservationKind::*;

// The batch knob is process-wide. Keep both settings isolated from other ABI tests.
fn in_both_modes(test: &str, check: impl FnOnce(bool)) {
    const CHILD: &str = "DPC_OBSERVATION_TEST_BATCH";
    if let Some(mode) = crate::diag_env::diag_env(CHILD) {
        return check(mode == "1");
    }
    let module = "task_dispatch::tests::raw_dpc_session_integration::committed_observations";
    for mode in ["1", "0"] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("{module}::{test}")])
            .env(CHILD, mode)
            .env("FN64_RAW_DPC_TASK_BATCH", mode)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "batch={mode}: {stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

const XBUS: u32 = 0x100;
const DRAM: u32 = 0x400;
const FULL_SYNC_WORDS: [u32; 2] = [(FULL_SYNC as u32) << 24, 0];

fn setup(program: &[u32]) -> Vec<u8> {
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    prepare_renderer_rdram(&mut rdram);
    register_session_backend(rdram.len());
    crate::set_render_batch_observation_enabled(true);
    with_host(|host| {
        let memory = host.device_fabric.rsp_memory_mut();
        audio_priority_join::write_imem_program(memory, program);
        memory
            .write_bytes(
                RspMemAddr::from_parts(RspMemoryBank::Dmem, XBUS as u16),
                &words_to_be_bytes(&FULL_SYNC_WORDS),
            )
            .unwrap();
    });
    rdram
}

fn xbus_commit() -> RspRdpObservationKind {
    XbusDpcCommitted {
        start: XBUS,
        end: XBUS + 8,
        command_sha256: Sha256::digest(words_to_be_bytes(&FULL_SYNC_WORDS)).into(),
    }
}

fn check_history(expected: &[RspRdpObservationKind], batch_sizes: &[usize]) {
    let events = copy_rsp_rdp_observations();
    assert!(events
        .iter()
        .all(|event| event.at == Cycles::new(sim_time())));
    assert_eq!(
        events
            .into_iter()
            .map(|event| event.kind)
            .collect::<Vec<_>>(),
        expected
    );
    let mut batches = Vec::new();
    crate::drain_render_batch_observations(&mut batches);
    assert_eq!(
        batches.iter().map(|b| b.member_count).collect::<Vec<_>>(),
        batch_sizes
    );
    teardown();
}

pub fn raw_sp_xbus_commits_once() {
    in_both_modes("raw_sp_xbus_commits_once", |batched| {
        let _rdram = setup(&[
            addiu_zero(2, 2),
            mtc0(2, 11),
            addiu_zero(2, XBUS),
            mtc0(2, 8),
            addiu_zero(2, XBUS + 8),
            mtc0(2, 9),
            0x0000_000d,
        ]);
        crate::pi::set_live_sp_pc(0);
        let first = with_host(|host| host.device_fabric.evidence_snapshot().next_event_sequence);
        assert!(crate::pi::write_live_device_mmio(0xFFFF_FFFF_A404_0010, 1));
        let after = with_host(|host| host.device_fabric.evidence_snapshot());
        // A batch reserves two extra sequence slots per FullSync site.
        let sp = first + if batched { 3 } else { 1 };
        assert_eq!(after.pending_sp_token, Some(sp));
        assert_eq!(after.pending_dp_token, Some(sp + 1));
        assert_eq!(after.next_event_sequence, sp + 2);
        assert!(after.pending_dpc.is_none());
        assert_eq!(after.guest.dpc_current, XBUS + 8);
        check_history(&[xbus_commit()], if batched { &[1] } else { &[] });
    });
}

pub fn mmio_full_sync_commits_once() {
    in_both_modes("mmio_full_sync_commits_once", |_| {
        let mut rdram = setup(&[0x0000_000d]);
        let words = FULL_SYNC_WORDS;
        rdram[DRAM as usize..DRAM as usize + 8].copy_from_slice(&words_to_rdram_bytes(&words));
        assert!(crate::pi::write_live_device_mmio(
            0xFFFF_FFFF_A410_0000,
            DRAM
        ));
        assert!(crate::pi::write_live_device_mmio(
            0xFFFF_FFFF_A410_0004,
            DRAM + 8
        ));
        assert!(with_host(|host| host.device_fabric.snapshot().dp_busy));
        check_history(
            &[DramDpcCommitted {
                start: DRAM,
                end: DRAM + 8,
                command_sha256: Sha256::digest(words_to_be_bytes(&words)).into(),
            }],
            &[],
        );
    });
}

pub fn mixed_sources_follow_overlay_recognition() {
    in_both_modes("mixed_sources_follow_overlay_recognition", |batched| {
        let words = one_load_block_words();
        let end = DRAM + words.len() as u32 * 4;
        // DMA eight bytes into IMEM at 0x80, then submit DRAM followed by XBUS.
        let mut rdram = setup(&[
            addiu_zero(2, 0x200),
            mtc0(2, 1),
            addiu_zero(2, 0x1080),
            mtc0(2, 0),
            addiu_zero(2, 7),
            mtc0(2, 2),
            addiu_zero(2, DRAM),
            mtc0(2, 8),
            addiu_zero(2, end),
            mtc0(2, 9),
            addiu_zero(2, 2),
            mtc0(2, 11),
            addiu_zero(2, XBUS),
            mtc0(2, 8),
            addiu_zero(2, XBUS + 8),
            mtc0(2, 9),
            0x0000_000d,
        ]);
        rdram[0x200..0x208].fill(0x42);
        rdram[DRAM as usize..end as usize].copy_from_slice(&words_to_rdram_bytes(&words));
        let task_addr = RdramAddr::from_offset(0x40);
        install_running_task_lineage(task_addr, RspTaskAdmissionGeneration::first());
        let data =
            unsafe { task_microcode_data_identity(rdram.as_mut_ptr(), task_addr, 0x8000_0200, 8) };
        let (generation, mut imem) = with_host(|host| {
            let memory = host.device_fabric.rsp_memory();
            (memory.imem_generation(), *memory.bank(RspMemoryBank::Imem))
        });
        let initial = imem_sha256(&imem);
        imem[0x80..0x88].fill(0x42);
        let replaced = imem_sha256(&imem);
        unsafe {
            dispatch_lle_task(
                rdram.as_mut_ptr(),
                Some(task_addr),
                true,
                None,
                Some(data),
                None,
                None,
            )
        };
        let recognition = |imem_generation, text_sha256| MicrocodeRecognition {
            task_addr,
            imem_generation,
            text_sha256,
            data_addr: data.addr,
            data_size: data.size,
            data_sha256: data.sha256,
            family: None,
        };
        check_history(
            &[
                recognition(generation, initial),
                ImemReplacementCommitted {
                    task_addr,
                    imem_generation: generation + 1,
                    text_sha256: replaced,
                },
                recognition(generation + 1, replaced),
                DramDpcCommitted {
                    start: DRAM,
                    end,
                    command_sha256: Sha256::digest(words_to_be_bytes(&words)).into(),
                },
                xbus_commit(),
            ],
            if batched { &[2] } else { &[] },
        );
    });
}

pub fn register_coverage_split_detach_rebind_fills_only_the_new_target() {
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    prepare_renderer_rdram(&mut rdram);
    register_session_backend_for_fills(rdram.len());
    let previous = 0x2000;
    rdram[previous..previous + FILL_TARGET_BYTES].fill(0x55);
    rdram[..FILL_TARGET_BYTES].fill(0xaa);
    dispatch_words(
        &mut rdram,
        &[
            set_color_image_rgba16()[0],
            previous as u32,
            0xfe00_0000,
            0x3000,
        ],
    );
    dispatch_words(
        &mut rdram,
        &[
            0xff88_1c07,
            0x0080_0000,
            0xfe00_0000,
            0x0080_0000,
            0xf100_0000,
            u32::MAX,
        ],
    );
    let mut words = vec![
        0xe700_0000,
        0,
        0xfe00_0000,
        0x5000,
        0xed00_0000,
        (FILL_TARGET_WIDTH << 14) | (FILL_TARGET_HEIGHT << 2),
    ];
    words.extend(whole_target_fill_words());
    words.extend(FULL_SYNC_WORDS);
    dispatch_words(&mut rdram, &words);
    assert_eq!(
        read_fill_target_logical(&rdram),
        expected_whole_target_image(0x0842_1085)
    );
    assert_eq!(rdram[..FILL_TARGET_BYTES], [0xaa; FILL_TARGET_BYTES]);
    assert_eq!(
        rdram[previous..previous + FILL_TARGET_BYTES],
        [0x55; FILL_TARGET_BYTES]
    );
    let snapshot = with_host(|host| host.device_fabric.evidence_snapshot());
    assert!(snapshot.pending_dp_token.is_some());
    assert_eq!(
        snapshot
            .scheduled_events
            .iter()
            .filter(|event| event.kind == fn64_runtime::device::ScheduledDeviceEventKind::Dp)
            .count(),
        1
    );
    teardown();
}
