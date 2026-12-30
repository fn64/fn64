use super::*;

#[test]
fn second_raw_full_sync_rejects_before_renderer_or_rdram_mutation() {
    const FIRST: usize = 0x100;
    const SECOND: usize = 0x108;
    const MUTATION: usize = 0x400;

    crate::load_rom(Vec::new());
    let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
    rdram[FIRST..FIRST + 4].copy_from_slice(&0xe900_0000u32.to_ne_bytes());
    rdram[SECOND..SECOND + 4].copy_from_slice(&0xe900_0000u32.to_ne_bytes());
    let calls = Rc::new(Cell::new(0));
    set_render_backend(
        Box::new(MutatingRawBackend {
            calls: Rc::clone(&calls),
            outcome: RawMutationOutcome::Complete,
            mutation_offset: MUTATION,
        }),
        rdram.len(),
    );

    unsafe { dispatch_raw_rdp(rdram.as_mut_ptr(), FIRST as u32, SECOND as u32) };
    assert_eq!(calls.get(), 1);
    let before_rdram = rdram.clone();
    let before_device = with_host(|host| host.device_fabric.snapshot());
    let before_observations = copy_rsp_rdp_observations();

    let rejected = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        dispatch_raw_rdp(rdram.as_mut_ptr(), SECOND as u32, (SECOND + 8) as u32)
    }))
    .expect_err("a second unserviced raw FullSync must remain loud");

    assert!(panic_message(rejected.as_ref()).contains("graphics task start while DP is busy"));
    assert_eq!(
        calls.get(),
        1,
        "the occupied DP slot must reject before renderer entry"
    );
    assert_eq!(rdram, before_rdram);
    assert_eq!(
        with_host(|host| host.device_fabric.snapshot()),
        before_device
    );
    assert_eq!(copy_rsp_rdp_observations(), before_observations);
}

/// The rename is only honest if the retired spelling is LOUD: an unset var
/// means "feature off", so a silently-ignored `OOT_*` name would let a
/// stale invocation look like a clean run while measuring the wrong thing.
/// Every retired name must reach a message naming its replacement -- that
/// string is the whole trap, and a typo'd table entry would gut it.
#[test]
fn every_legacy_env_var_names_its_replacement() {
    for (old, new) in RENAMED_ENV_VARS {
        assert!(old.starts_with("OOT_") && new.starts_with("FN64_"));
        let message = legacy_env_var_message(old, new);
        assert!(
            message.contains(new),
            "the trap for {old} must name {new}, or the operator cannot act on it"
        );
    }
}

/// Interleaving closed: a scheduler loads its next task while the previous
/// task's SP completion is still scheduled. The public load sequence polls
/// `SP_STATUS` for HALT, so guest time passes to that completion -- delivering
/// its `OS_EVENT_SP` -- before the new task is admitted.
#[test]
fn os_sp_task_load_polls_for_halt_until_the_running_task_completes() {
    const TASK_OFFSET: usize = 0x100;
    const BOOT_OFFSET: u32 = 0x200;
    const SP_DONE_MSG: u32 = 0x44;
    const SP_LATENCY: u64 = 500;
    const OS_EVENT_SP: u32 = 4;
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    crate::load_rom_with_fixed_pi_latency(vec![0; 0x100], 1);
    let rdram = process_lifetime_rdram();
    write_test_task_header(
        rdram,
        TASK_OFFSET,
        OsTaskHeader {
            task_type: fn64_runtime::M_GFXTASK,
            ucode_boot: 0x8000_0000 | BOOT_OFFSET,
            ucode_boot_size: 8,
            ..OsTaskHeader::default()
        },
    );
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    let queue = RdramAddr::from_offset(0x300);
    with_executor(|exec| {
        exec.create_mesg_queue(queue, 2);
        exec.set_event_mesg(OS_EVENT_SP, queue, SP_DONE_MSG);
    });
    crate::pi::start_live_rcp_task_with_latency(
        fn64_runtime::RcpTaskCompletionPlan::SpOnly,
        SP_LATENCY,
    )
    .unwrap();
    let fn64_runtime::SpHaltWait::CompletesAt(halts_at) = crate::pi::live_sp_halt_wait() else {
        panic!("the running task's completion is scheduled")
    };
    let observed = Rc::new(RefCell::new(None));
    let rdram_ptr = rdram.as_mut_ptr() as usize;
    spawn_test_thread(1, 10, {
        let observed = Rc::clone(&observed);
        move || {
            let mut ctx = ctx_zeroed();
            ctx.r4 = 0x8000_0000 + TASK_OFFSET as u64;
            unsafe { osSpTaskLoad_recomp(rdram_ptr as *mut u8, &mut ctx) };
            let loaded_at = crate::sim_time();
            let sp_event = with_executor(|exec| exec.recv_mesg(1, queue, false));
            let second = with_executor(|exec| exec.recv_mesg(1, queue, false));
            *observed.borrow_mut() = Some((loaded_at, sp_event, second));
        }
    });
    run_to_idle();

    let (loaded_at, sp_event, second) = observed
        .borrow_mut()
        .take()
        .expect("osSpTaskLoad returned to its guest caller");
    assert_eq!(
        loaded_at,
        halts_at.get(),
        "the HALT poll ends on the cycle the running task halts"
    );
    assert_eq!(
        sp_event,
        RecvMesgOutcome::Delivered(SP_DONE_MSG),
        "the previous task's SP interrupt is delivered before the load returns"
    );
    assert_eq!(
        second,
        RecvMesgOutcome::WouldBlock,
        "the SP completion posts its event exactly once"
    );
    assert_eq!(
        crate::pi::live_sp_halt_wait(),
        fn64_runtime::SpHaltWait::Halted
    );
}

/// Interleaving closed: two OS timers expire, then the running task halts,
/// all while a load polls for HALT, and all three post to the one-slot queue
/// a higher-priority thread drains. Each poll charge ends at the next
/// deadline, so the receiver runs between them; one charge spanning the whole
/// SP latency would commit all three at once, filling the queue and dropping
/// the SP message.
#[test]
fn os_sp_task_load_poll_lets_a_woken_higher_priority_thread_run_between_deadlines() {
    const TASK_OFFSET: usize = 0x100;
    const BOOT_OFFSET: u32 = 0x200;
    const MQ_VRAM: u64 = 0xFFFF_FFFF_8000_0300;
    const MSG_OUT_VRAM: u64 = 0xFFFF_FFFF_8000_0400;
    const MSG_OUT_OFFSET: usize = 0x400;
    const SP_LATENCY: u64 = 20_000;
    const OS_EVENT_SP: u32 = 4;
    const MESSAGES: [u32; 3] = [0x11, 0x22, 0x44];
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    crate::load_rom_with_fixed_pi_latency(vec![0; 0x100], 1);
    let rdram = process_lifetime_rdram();
    write_test_task_header(
        rdram,
        TASK_OFFSET,
        OsTaskHeader {
            task_type: fn64_runtime::M_GFXTASK,
            ucode_boot: 0x8000_0000 | BOOT_OFFSET,
            ucode_boot_size: 8,
            ..OsTaskHeader::default()
        },
    );
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    let queue = RdramAddr::from_gpr(MQ_VRAM);
    crate::pi::start_live_rcp_task_with_latency(
        fn64_runtime::RcpTaskCompletionPlan::SpOnly,
        SP_LATENCY,
    )
    .unwrap();
    let fn64_runtime::SpHaltWait::CompletesAt(halts_at) = crate::pi::live_sp_halt_wait() else {
        panic!("the running task's completion is scheduled")
    };
    let start = crate::sim_time();
    let timer_deadlines = [start + 1_000, start + 2_000];
    assert!(timer_deadlines[1] < halts_at.get());
    with_executor(|exec| {
        exec.create_mesg_queue(queue, 1);
        exec.set_event_mesg(OS_EVENT_SP, queue, MESSAGES[2]);
        for (deadline, msg) in timer_deadlines.iter().zip(MESSAGES) {
            exec.set_timer(deadline - start, 0, queue, msg, 1);
        }
    });
    let rdram_ptr = rdram.as_mut_ptr() as usize;
    let received = Rc::new(RefCell::new(Vec::new()));
    spawn_test_thread(2, 20, {
        let received = Rc::clone(&received);
        move || {
            for _ in MESSAGES {
                let mut ctx = ctx_with(MQ_VRAM, MSG_OUT_VRAM, 1);
                unsafe { crate::osRecvMesg_recomp(rdram_ptr as *mut u8, &mut ctx) };
                let rdram = unsafe {
                    std::slice::from_raw_parts(rdram_ptr as *const u8, MSG_OUT_OFFSET + 4)
                };
                let msg = u32::from_ne_bytes(
                    rdram[MSG_OUT_OFFSET..MSG_OUT_OFFSET + 4]
                        .try_into()
                        .unwrap(),
                );
                received.borrow_mut().push((crate::sim_time(), msg));
            }
        }
    });
    let loaded = Rc::new(Cell::new(false));
    spawn_test_thread(1, 10, {
        let loaded = Rc::clone(&loaded);
        move || {
            let mut ctx = ctx_zeroed();
            ctx.r4 = 0x8000_0000 + TASK_OFFSET as u64;
            unsafe { osSpTaskLoad_recomp(rdram_ptr as *mut u8, &mut ctx) };
            loaded.set(true);
        }
    });
    run_to_idle();

    assert!(loaded.get(), "osSpTaskLoad returned to its guest caller");
    assert_eq!(
        *received.borrow(),
        vec![
            (timer_deadlines[0], MESSAGES[0]),
            (timer_deadlines[1], MESSAGES[1]),
            (halts_at.get(), MESSAGES[2]),
        ],
        "the receiver runs at each deadline the poll stops on, so no message finds the queue full"
    );
}

/// Interleaving closed: a load polls for HALT while a chunked HLE task is
/// still mid-display-list with no completion scheduled. Its chunks advance
/// only at a host boundary, which a runnable poller never yields to; the
/// poll steps them itself until the completion is scheduled.
#[test]
fn os_sp_task_load_steps_the_chunked_hle_task_it_polls_on() {
    use fn64_render_reference::{gbi, ReferenceBackend};
    const VTX_ADDR: usize = 0x1000;
    const DL_ADDR: usize = 0x2000;
    const HEADER_OFF: usize = 0x10;
    const NEXT_TASK_OFF: usize = 0x3000;
    const NEXT_BOOT_OFF: u32 = 0x3100;
    const STEP_BOUND: usize = 64;

    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    crate::load_rom(Vec::new());
    let mut rdram = vec![0u8; 0x4000];
    for (i, (xy, rgba)) in [
        ([8i16, 8], [255u8, 0, 0, 255]),
        ([56, 8], [0, 255, 0, 255]),
        ([32, 56], [0, 0, 255, 255]),
    ]
    .iter()
    .enumerate()
    {
        let off = VTX_ADDR + i * 16;
        rdram[off..off + 2].copy_from_slice(&xy[0].to_be_bytes());
        rdram[off + 2..off + 4].copy_from_slice(&xy[1].to_be_bytes());
        rdram[off + 12..off + 16].copy_from_slice(rgba);
    }
    let mut dl = Vec::new();
    dl.extend_from_slice(&(((gbi::G_VTX as u32) << 24) | (3u32 << 12)).to_be_bytes());
    dl.extend_from_slice(&(VTX_ADDR as u32).to_be_bytes());
    for _ in 0..2 {
        dl.extend_from_slice(&((gbi::G_TRI1 as u32) << 24).to_be_bytes());
        dl.extend_from_slice(&((1u32 << 8) | 2u32).to_be_bytes());
    }
    dl.extend_from_slice(&((gbi::G_ENDDL as u32) << 24).to_be_bytes());
    dl.extend_from_slice(&0u32.to_be_bytes());
    rdram[DL_ADDR..DL_ADDR + dl.len()].copy_from_slice(&dl);
    rdram[HEADER_OFF..HEADER_OFF + 4].copy_from_slice(&fn64_runtime::M_GFXTASK.to_ne_bytes());
    rdram[HEADER_OFF + 0x30..HEADER_OFF + 0x34].copy_from_slice(&(DL_ADDR as u32).to_ne_bytes());

    let mut ctx = ctx_zeroed();
    ctx.r4 = 0x8000_0000 + HEADER_OFF as u64;
    admit_synthetic_hle_task(&mut rdram, HEADER_OFF, &mut ctx);
    let mut backend = ReferenceBackend::new().with_clear_color([1, 2, 3, 255]);
    backend.create(&RenderConfig::ntsc(64, 64)).unwrap();
    prepare_renderer_rdram(&mut rdram);
    write_test_task_header(
        &mut rdram,
        NEXT_TASK_OFF,
        OsTaskHeader {
            task_type: fn64_runtime::M_GFXTASK,
            ucode_boot: 0x8000_0000 | NEXT_BOOT_OFF,
            ucode_boot_size: 8,
            ..OsTaskHeader::default()
        },
    );
    set_render_backend(Box::new(backend), rdram.len());
    unsafe { osSpTaskStartGo_recomp(rdram.as_mut_ptr(), &mut ctx) };
    assert_eq!(
        crate::pi::live_sp_halt_wait(),
        fn64_runtime::SpHaltWait::RunningUnscheduled,
        "the first chunk leaves the task running with no completion scheduled"
    );

    let rdram_ptr = rdram.as_mut_ptr() as usize;
    let loaded = Rc::new(Cell::new(false));
    spawn_test_thread(1, 10, {
        let loaded = Rc::clone(&loaded);
        move || {
            let mut ctx = ctx_zeroed();
            ctx.r4 = 0x8000_0000 + NEXT_TASK_OFF as u64;
            unsafe { osSpTaskLoad_recomp(rdram_ptr as *mut u8, &mut ctx) };
            loaded.set(true);
        }
    });
    for _ in 0..STEP_BOUND {
        if loaded.get() || !run_one_step() {
            break;
        }
    }

    assert!(
        loaded.get(),
        "the load's HALT poll did not finish within {STEP_BOUND} scheduling steps"
    );
    assert!(!hle_render_needs_progress());
    assert_eq!(last_render_error(), None);
}

/// `SP_STATUS` write command bit 0: clear HALT.
const SP_CLR_HALT: u32 = 1 << 0;

#[test]
fn os_sp_task_load_traps_when_halt_is_clear_with_no_task_in_flight() {
    assert_subprocess_aborts_with(
        "task_dispatch::tests::dispatch_b::__os_sp_task_load_halt_clear_no_task_abort_subprocess_entry",
        "osSpTaskLoad_recomp",
        "has HALT clear with no RSP task in flight",
    );
}

#[test]
#[ignore]
fn __os_sp_task_load_halt_clear_no_task_abort_subprocess_entry() {
    if crate::diag_env::diag_env_present("FN64_ABI_RUN_ABORT_CHECK") {
        crate::load_rom(Vec::new());
        let rdram = process_lifetime_rdram();
        crate::pi::write_live_sp_status(SP_CLR_HALT);
        let mut ctx = ctx_zeroed();
        ctx.r4 = 0x8000_0100;
        unsafe { osSpTaskLoad_recomp(rdram.as_mut_ptr(), &mut ctx) };
    }
}

#[test]
fn os_sp_task_load_of_a_busy_rsp_traps_without_a_guest_coroutine() {
    assert_subprocess_aborts_with(
        "task_dispatch::tests::dispatch_b::__os_sp_task_load_busy_without_coroutine_abort_subprocess_entry",
        "osSpTaskLoad_recomp",
        "with no guest coroutine running",
    );
}

#[test]
#[ignore]
fn __os_sp_task_load_busy_without_coroutine_abort_subprocess_entry() {
    if crate::diag_env::diag_env_present("FN64_ABI_RUN_ABORT_CHECK") {
        crate::load_rom(Vec::new());
        let rdram = process_lifetime_rdram();
        crate::pi::start_live_rcp_task_with_latency(
            fn64_runtime::RcpTaskCompletionPlan::SpOnly,
            500,
        )
        .unwrap();
        let mut ctx = ctx_zeroed();
        ctx.r4 = 0x8000_0100;
        unsafe { osSpTaskLoad_recomp(rdram.as_mut_ptr(), &mut ctx) };
    }
}

#[test]
fn os_sp_task_load_admits_complete_header_and_rspboot_to_persistent_rsp_memory() {
    const TASK_OFFSET: usize = 0x100;
    const BOOT_OFFSET: usize = 0x200;
    crate::load_rom_with_fixed_pi_latency(vec![0; 0x100], 1);
    let mut rdram = vec![0u8; 0x400];
    let header = OsTaskHeader {
        task_type: fn64_runtime::M_GFXTASK,
        flags: 0x1122_3344,
        ucode_boot: 0x8000_0000 | BOOT_OFFSET as u32,
        ucode_boot_size: 13,
        ucode: 0x3456,
        ucode_size: 0x789A,
        ucode_data: 0xBCDE,
        ucode_data_size: 0x20,
        dram_stack: 0x1234,
        dram_stack_size: 0x40,
        output_buff: 0x5678,
        output_buff_size: 0x9ABC,
        data_ptr: 0xDEF0,
        data_size: 0x80,
        yield_data_ptr: 0x1357,
        yield_data_size: 0x2468,
    };
    let words = [
        header.task_type,
        header.flags,
        header.ucode_boot,
        header.ucode_boot_size,
        header.ucode,
        header.ucode_size,
        header.ucode_data,
        header.ucode_data_size,
        header.dram_stack,
        header.dram_stack_size,
        header.output_buff,
        header.output_buff_size,
        header.data_ptr,
        header.data_size,
        header.yield_data_ptr,
        header.yield_data_size,
    ];
    for (index, word) in words.into_iter().enumerate() {
        let start = TASK_OFFSET + index * 4;
        rdram[start..start + 4].copy_from_slice(&word.to_ne_bytes());
    }
    let boot = (0..16).map(|value| 0xA0 + value).collect::<Vec<u8>>();
    {
        let mut view = fn64_runtime::RdramViewMut::from_storage(&mut rdram);
        for (index, byte) in boot.iter().copied().enumerate() {
            view.write_u8(RdramAddr::from_offset((BOOT_OFFSET + index) as u32), byte);
        }
    }
    let prior_count = with_executor(|exec| exec.task_log().submissions().len());
    crate::set_trace_enabled(true);
    let prior_starts = crate::copy_trace()
        .iter()
        .filter(|event| {
            matches!(
                event.kind,
                fn64_runtime::TraceKind::TaskSubmit {
                    task_kind: fn64_runtime::TaskKind::Graphics,
                    ucode,
                } if ucode == header.ucode
            )
        })
        .count();
    let mut ctx = ctx_zeroed();
    ctx.r4 = 0x8000_0000 + TASK_OFFSET as u64;
    unsafe { osSpTaskLoad_recomp(rdram.as_mut_ptr(), &mut ctx) };

    with_host(|host| {
        let rsp = host.device_fabric.rsp_memory();
        assert_eq!(
            rsp.read_bytes(fn64_runtime::RspMemAddr::from_register(0x1000), 16)
                .unwrap(),
            boot
        );
        let task = rsp
            .read_bytes(fn64_runtime::RspMemAddr::from_register(0x0FC0), 64)
            .unwrap();
        assert_eq!(&task[0..4], &header.task_type.to_be_bytes());
        assert_eq!(&task[8..12], &header.ucode_boot.to_be_bytes());
        assert_eq!(&task[60..64], &header.yield_data_size.to_be_bytes());
        assert_eq!(rsp.imem_generation(), 1);
    });
    assert_eq!(
        crate::pi::read_live_device_mmio(0xFFFF_FFFF_A408_0000),
        Some(0)
    );
    with_executor(|exec| {
        assert_eq!(exec.task_log().submissions().len(), prior_count + 1);
        assert_eq!(exec.task_log().submissions().last(), Some(&header));
    });
    assert_eq!(
        crate::copy_trace()
            .iter()
            .filter(|event| {
                matches!(
                    event.kind,
                    fn64_runtime::TraceKind::TaskSubmit {
                        task_kind: fn64_runtime::TaskKind::Graphics,
                        ucode,
                    } if ucode == header.ucode
                )
            })
            .count(),
        prior_starts,
        "osSpTaskLoad admission cannot emit the StartGo-qualified TaskSubmit trace"
    );
}

#[test]
fn repeated_task_load_uses_the_cpu_cached_rspboot_image_after_rsp_dma_writes() {
    const HEADER: usize = 0x40;
    let mut rdram = vec![0u8; 0x200];
    rdram[HEADER..HEADER + 4].copy_from_slice(&fn64_runtime::M_GFXTASK.to_ne_bytes());
    let mut ctx = ctx_zeroed();
    ctx.r4 = 0x8000_0000 + HEADER as u64;
    with_host(|host| host.rsp_boot_images.clear());
    admit_synthetic_hle_task(&mut rdram, HEADER, &mut ctx);
    let boot_off = u32::from_ne_bytes(rdram[HEADER + 8..HEADER + 12].try_into().unwrap());
    let original = with_host(|host| {
        host.device_fabric
            .rsp_memory()
            .read_bytes(fn64_runtime::RspMemAddr::from_register(0x1000), 8)
            .unwrap()
    });

    fn64_runtime::RdramViewMut::from_storage(&mut rdram)
        .write_logical_bytes(RdramAddr::from_offset(boot_off), &[0; 8]);
    unsafe { osSpTaskLoad_recomp(rdram.as_mut_ptr(), &mut ctx) };

    let mut physical = [0xff; 8];
    fn64_runtime::RdramView::from_storage(&rdram)
        .copy_logical_bytes(RdramAddr::from_offset(boot_off), &mut physical);
    assert_eq!(physical, [0; 8], "the RSP's physical write stays visible");
    with_host(|host| {
        assert_eq!(
            host.device_fabric
                .rsp_memory()
                .read_bytes(fn64_runtime::RspMemAddr::from_register(0x1000), 8)
                .unwrap(),
            original,
            "osSpTaskLoad must re-DMA the CPU-cached boot text"
        );
    });
}

#[test]
fn hle_rspboot_commits_overlay_and_stops_before_executing_loaded_ucode() {
    const HEADER: usize = 0x40;
    let mut rdram = vec![0u8; 0x200];
    rdram[HEADER..HEADER + 4].copy_from_slice(&fn64_runtime::M_GFXTASK.to_ne_bytes());
    let mut ctx = ctx_zeroed();
    ctx.r4 = 0x8000_0000 + HEADER as u64;
    admit_synthetic_hle_task(&mut rdram, HEADER, &mut ctx);
    let task_addr = RdramAddr::from_offset(HEADER as u32);
    let loaded = take_loaded_rsp_task(task_addr);
    retain_started_rsp_task_lineage(loaded, None);
    let ucode_off = u32::from_ne_bytes(rdram[HEADER + 0x10..HEADER + 0x14].try_into().unwrap());
    for (index, word) in [0x2405_5678u32, 0xac05_0100].into_iter().enumerate() {
        let offset = ucode_off as usize + index * 4;
        rdram[offset..offset + 4].copy_from_slice(&word.to_ne_bytes());
    }
    let generation_before = with_host(|host| host.device_fabric.rsp_memory().imem_generation());

    let boot = unsafe { dispatch_hle_rspboot(rdram.as_mut_ptr(), task_addr) };

    assert_eq!(boot.rsp_cycles, SYNTHETIC_RSPBOOT_RSP_CYCLES);
    assert_eq!(boot.task.task_type, fn64_runtime::M_GFXTASK);
    with_host(|host| {
        let fabric = &host.device_fabric;
        assert_eq!(fabric.sp_pc(), 0x80);
        assert_eq!(fabric.rsp_memory().imem_generation(), generation_before + 1);
        assert_eq!(
            fabric
                .rsp_memory()
                .read_word(fn64_runtime::RspMemAddr::from_parts(
                    fn64_runtime::RspMemoryBank::Dmem,
                    0x100,
                ))
                .unwrap(),
            0,
            "the first loaded-ucode instruction must remain behind the HLE boundary"
        );
        assert_eq!(
            fabric
                .rsp_memory()
                .read_word(fn64_runtime::RspMemAddr::from_parts(
                    fn64_runtime::RspMemoryBank::Imem,
                    0x80,
                ))
                .unwrap(),
            0x2405_5678
        );
    });
}

#[test]
fn hle_rspboot_traps_if_boot_breaks_before_loading_ucode() {
    const HEADER: usize = 0x40;
    let mut rdram = vec![0u8; 0x200];
    rdram[HEADER..HEADER + 4].copy_from_slice(&fn64_runtime::M_GFXTASK.to_ne_bytes());
    let mut ctx = ctx_zeroed();
    ctx.r4 = 0x8000_0000 + HEADER as u64;
    admit_synthetic_hle_task(&mut rdram, HEADER, &mut ctx);
    let task_addr = RdramAddr::from_offset(HEADER as u32);
    let loaded = take_loaded_rsp_task(task_addr);
    retain_started_rsp_task_lineage(loaded, None);
    with_host(|host| {
        host.device_fabric
            .rsp_memory_mut()
            .write_word(
                fn64_runtime::RspMemAddr::from_parts(fn64_runtime::RspMemoryBank::Imem, 0),
                0x0000_000d,
            )
            .unwrap();
    });

    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        dispatch_hle_rspboot(rdram.as_mut_ptr(), task_addr)
    }))
    .expect_err("rspboot BREAK before ucode must trap");
    assert!(panic_message(panic.as_ref())
        .contains("RSP HLE rspboot reached BREAK before entering DMA-loaded ucode"));
}

#[test]
fn direct_imem_shape_requires_the_admitted_boot_copy_to_cover_the_ucode() {
    let direct = OsTaskHeader {
        ucode_boot: 0x8000_0200,
        ucode_boot_size: 0x1000,
        ucode: 0xA000_0200,
        ucode_size: 0x1000,
        ..Default::default()
    };
    assert_eq!(
        admitted_task_image_shape(&direct),
        AdmittedTaskImageShape::DirectImem
    );
    assert_eq!(
        admitted_task_image_shape(&OsTaskHeader {
            ucode_boot_size: 8,
            ucode_size: 16,
            ..direct
        }),
        AdmittedTaskImageShape::BootOverlay,
        "equal pointers alone must not bypass rspboot when the admitted copy is incomplete"
    );
}

#[test]
fn direct_imem_rejects_prior_inflight_owner_before_backend_entry() {
    const TASK: u32 = 0x40;
    const IMAGE: u32 = 0x100;
    crate::load_rom(Vec::new());
    let mut rdram = vec![0u8; 0x200];
    prepare_renderer_rdram(&mut rdram);
    let calls = std::rc::Rc::new(Cell::new(0));
    set_render_backend(
        Box::new(CountingPanicRenderBackend(calls.clone())),
        rdram.len(),
    );
    install_running_task_lineage(
        RdramAddr::from_offset(TASK),
        RspTaskAdmissionGeneration::new(NonZeroU64::new(2).unwrap()),
    );
    with_host(|host| {
        host.rsp_interpreter_state = RspInterpreterStateEvidenceSnapshot::InFlight {
            owner: RspInterpreterOwner::task(0x180, RspTaskAdmissionGeneration::first()),
        };
    });

    let rejected = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _state =
            unsafe { begin_direct_hle_phase(rdram.as_mut_ptr(), RdramAddr::from_offset(TASK)) };
        let _ = unsafe {
            dispatch_gfx_task_chunk(
                rdram.as_mut_ptr(),
                &direct_imem_test_header(IMAGE),
                fn64_render::RenderTaskStep::Start,
                0,
            )
        };
    }));

    assert!(rejected.is_err());
    assert_eq!(calls.get(), 0, "backend ran before owner admission");
    assert_eq!(
        crate::host_evidence_snapshot().rsp_interpreter_state,
        RspInterpreterStateEvidenceSnapshot::InFlight {
            owner: RspInterpreterOwner::task(0x180, RspTaskAdmissionGeneration::first()),
        }
    );
}

#[test]
fn direct_imem_backend_panic_leaves_same_task_inflight() {
    const TASK: u32 = 0x40;
    const IMAGE: u32 = 0x100;
    crate::load_rom(Vec::new());
    let mut rdram = vec![0u8; 0x200];
    prepare_renderer_rdram(&mut rdram);
    let calls = std::rc::Rc::new(Cell::new(0));
    set_render_backend(
        Box::new(CountingPanicRenderBackend(calls.clone())),
        rdram.len(),
    );
    install_running_task_lineage(
        RdramAddr::from_offset(TASK),
        RspTaskAdmissionGeneration::first(),
    );

    let rejected = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _state =
            unsafe { begin_direct_hle_phase(rdram.as_mut_ptr(), RdramAddr::from_offset(TASK)) };
        let _ = unsafe {
            dispatch_gfx_task_chunk(
                rdram.as_mut_ptr(),
                &direct_imem_test_header(IMAGE),
                fn64_render::RenderTaskStep::Start,
                0,
            )
        };
    }));

    assert!(rejected.is_err());
    assert_eq!(calls.get(), 1);
    assert_eq!(
        crate::host_evidence_snapshot().rsp_interpreter_state,
        RspInterpreterStateEvidenceSnapshot::InFlight {
            owner: RspInterpreterOwner::task(TASK, RspTaskAdmissionGeneration::first()),
        }
    );
}

#[test]
fn direct_imem_resume_reclaims_same_suspended_owner() {
    const TASK: u32 = 0x40;
    with_host(|host| {
        *host = HostState::default();
        host.rsp_interpreter_state =
            RspInterpreterStateEvidenceSnapshot::HleCompatibilityUnavailable {
                owner: RspInterpreterOwner::task(TASK, RspTaskAdmissionGeneration::first()),
            };
    });
    install_running_task_lineage(
        RdramAddr::from_offset(TASK),
        RspTaskAdmissionGeneration::new(NonZeroU64::new(2).unwrap()),
    );

    resume_direct_hle_phase(RdramAddr::from_offset(TASK));

    assert_eq!(
        crate::host_evidence_snapshot().rsp_interpreter_state,
        RspInterpreterStateEvidenceSnapshot::InFlight {
            owner: RspInterpreterOwner::task(
                TASK,
                RspTaskAdmissionGeneration::new(NonZeroU64::new(2).unwrap(),)
            ),
        }
    );
}

#[test]
fn direct_imem_graphics_task_starts_lle_at_pc_zero_without_rspboot_overlay() {
    const HEADER: usize = 0x40;
    const IMAGE: usize = 0x100;
    const DATA: u32 = 0x181;
    const MUTATED_DATA: u32 = 0x1d1;
    const INITIAL_DATA: [u8; 5] = [0x01, 0x23, 0x45, 0x67, 0x89];
    const START_DATA: [u8; 5] = [0xfe, 0xdc, 0xba, 0x98, 0x76];
    const MUTATED_DATA_BYTES: [u8; 3] = [0xaa, 0xbb, 0xcc];
    crate::load_rom(Vec::new());
    let mut rdram = vec![0u8; 0x220];
    for (field, value) in [
        (0x00, fn64_runtime::M_GFXTASK),
        (0x08, 0x8000_0000 | IMAGE as u32),
        (0x0c, 12),
        (0x10, 0xA000_0000 | IMAGE as u32),
        (0x14, 12),
        (0x18, 0xA000_0000 | DATA),
        (0x1c, INITIAL_DATA.len() as u32),
    ] {
        rdram[HEADER + field..HEADER + field + 4].copy_from_slice(&value.to_ne_bytes());
    }
    for (index, word) in [0x2408_1234u32, 0xac08_0100, 0x0000_000d]
        .into_iter()
        .enumerate()
    {
        let offset = IMAGE + index * 4;
        rdram[offset..offset + 4].copy_from_slice(&word.to_ne_bytes());
    }
    {
        let mut view = fn64_runtime::RdramViewMut::from_storage(&mut rdram);
        for (offset, byte) in INITIAL_DATA.into_iter().enumerate() {
            view.write_u8(RdramAddr::from_offset(DATA + offset as u32), byte);
        }
    }
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    prepare_renderer_rdram(&mut rdram);
    set_render_backend_with_policy(
        Box::new(StatusRenderBackend(FrameStatus::Complete)),
        rdram.len(),
        GraphicsTaskExecutionPolicy::LleAccuracy,
    );
    let mut ctx = ctx_zeroed();
    ctx.r4 = 0x8000_0000 + HEADER as u64;
    let admitted_header = unsafe { read_os_task_header(rdram.as_mut_ptr(), HEADER) };
    unsafe { osSpTaskLoad_recomp(rdram.as_mut_ptr(), &mut ctx) };
    let admitted_snapshot = crate::host_evidence_snapshot();
    let admission_generation = admitted_snapshot
        .loaded_rsp_task
        .expect("loaded task evidence")
        .admission_generation;
    assert_eq!(
        admitted_snapshot.loaded_rsp_task,
        Some(LoadedRspTaskEvidenceSnapshot {
            task_offset: HEADER as u32,
            admission_generation,
            header: admitted_header,
            resumed_data_identity: None,
        })
    );
    assert_eq!(
        admitted_snapshot.next_rsp_task_admission_generation,
        admission_generation + 1
    );
    // StartGo hashes current bytes at the address/size admitted by Load.
    // Mutating the CPU header to a second source must not change that
    // admitted source, while mutation of source A's bytes remains visible.
    {
        let mut view = fn64_runtime::RdramViewMut::from_storage(&mut rdram);
        for (offset, byte) in START_DATA.into_iter().enumerate() {
            view.write_u8(RdramAddr::from_offset(DATA + offset as u32), byte);
        }
        for (offset, byte) in MUTATED_DATA_BYTES.into_iter().enumerate() {
            view.write_u8(RdramAddr::from_offset(MUTATED_DATA + offset as u32), byte);
        }
    }
    rdram[HEADER + 0x18..HEADER + 0x1c]
        .copy_from_slice(&(0xA000_0000 | MUTATED_DATA).to_ne_bytes());
    rdram[HEADER + 0x1c..HEADER + 0x20]
        .copy_from_slice(&(MUTATED_DATA_BYTES.len() as u32).to_ne_bytes());
    let expected_at = Cycles::new(sim_time());
    let (imem_generation, expected_digest) = with_host(|host| {
        let memory = host.device_fabric.rsp_memory();
        (
            memory.imem_generation(),
            imem_sha256(memory.bank(fn64_runtime::RspMemoryBank::Imem)),
        )
    });
    unsafe { osSpTaskStartGo_recomp(rdram.as_mut_ptr(), &mut ctx) };

    let host_evidence = crate::host_evidence_snapshot();
    assert_eq!(host_evidence.loaded_rsp_task, None);
    assert!(
        host_evidence.rsp_task_lineages.is_empty(),
        "a synchronous normal completion must retire its Running lineage"
    );
    assert!(matches!(
        host_evidence.rsp_interpreter_state,
        RspInterpreterStateEvidenceSnapshot::Exact(_)
    ));

    with_host(|host| {
        let fabric = &host.device_fabric;
        assert_eq!(
            fabric
                .rsp_memory()
                .read_word(fn64_runtime::RspMemAddr::from_parts(
                    fn64_runtime::RspMemoryBank::Dmem,
                    0x100,
                ))
                .unwrap(),
            0x0000_1234,
            "direct-image LLE must execute the instruction at admitted IMEM PC zero"
        );
        assert!(fabric.snapshot().sp_busy);
    });
    assert_eq!(
        copy_rsp_rdp_observations(),
        vec![RspRdpObservationEvent {
            at: expected_at,
            kind: RspRdpObservationKind::MicrocodeRecognition {
                task_addr: RdramAddr::from_offset(HEADER as u32),
                imem_generation,
                text_sha256: expected_digest,
                data_addr: RdramAddr::from_offset(DATA),
                data_size: START_DATA.len() as u32,
                data_sha256: Sha256::digest(START_DATA).into(),
                family: None,
            },
        }]
    );
    crate::advance_virtual_time(3);
}

#[test]
fn direct_imem_hle_needs_lle_replays_untouched_pc_zero_entry_through_public_task_path() {
    const HEADER: usize = 0x40;
    const IMAGE: usize = 0x100;
    const DATA: u32 = 0x180;
    crate::load_rom(Vec::new());
    let mut rdram = vec![0u8; 0x200];
    for (field, value) in [
        (0x00, fn64_runtime::M_GFXTASK),
        (0x08, 0x8000_0000 | IMAGE as u32),
        (0x0c, 12),
        (0x10, 0xa000_0000 | IMAGE as u32),
        (0x14, 12),
        (0x18, 0x8000_0000 | DATA),
        (0x1c, 4),
    ] {
        rdram[HEADER + field..HEADER + field + 4].copy_from_slice(&value.to_ne_bytes());
    }
    for (index, word) in [0x2408_1234u32, 0xac08_0100, 0x0000_000d]
        .into_iter()
        .enumerate()
    {
        let offset = IMAGE + index * 4;
        rdram[offset..offset + 4].copy_from_slice(&word.to_ne_bytes());
    }
    prepare_renderer_rdram(&mut rdram);
    set_render_backend_with_policy(
        Box::new(StatusRenderBackend(FrameStatus::NeedsLle {
            ucode_sha256: [0x42; 32],
        })),
        rdram.len(),
        GraphicsTaskExecutionPolicy::HleOptimized,
    );
    let mut ctx = ctx_zeroed();
    ctx.r4 = 0x8000_0000 + HEADER as u64;

    unsafe { osSpTaskLoad_recomp(rdram.as_mut_ptr(), &mut ctx) };
    unsafe { osSpTaskStartGo_recomp(rdram.as_mut_ptr(), &mut ctx) };

    let evidence = crate::host_evidence_snapshot();
    let RspInterpreterStateEvidenceSnapshot::Exact(state) = evidence.rsp_interpreter_state else {
        panic!("direct-IMEM NeedsLle fallback did not publish exact terminal state")
    };
    assert_eq!(state.gprs()[8], 0x1234);
    assert!(evidence.loaded_rsp_task.is_none());
    assert!(evidence.rsp_task_lineages.is_empty());
    with_host(|host| {
        assert_eq!(
            host.device_fabric
                .rsp_memory()
                .read_word(fn64_runtime::RspMemAddr::from_parts(
                    fn64_runtime::RspMemoryBank::Dmem,
                    0x100,
                ))
                .unwrap(),
            0x0000_1234
        );
    });
}

#[test]
fn yielded_resume_reuses_typed_original_data_lineage_until_rom_reset() {
    const TASK: u32 = 0x40;
    const ORIGINAL: u32 = 0x101;
    const YIELD: u32 = 0x181;
    const ORIGINAL_BYTES: [u8; 5] = [0x11, 0x22, 0x33, 0x44, 0x55];
    const YIELD_BYTES: [u8; 5] = [0xaa, 0xbb, 0xcc, 0xdd, 0xee];

    crate::load_rom(Vec::new());
    let mut rdram = vec![0u8; 0x200];
    {
        let mut view = fn64_runtime::RdramViewMut::from_storage(&mut rdram);
        for (offset, byte) in ORIGINAL_BYTES.into_iter().enumerate() {
            view.write_u8(RdramAddr::from_offset(ORIGINAL + offset as u32), byte);
        }
        for (offset, byte) in YIELD_BYTES.into_iter().enumerate() {
            view.write_u8(RdramAddr::from_offset(YIELD + offset as u32), byte);
        }
    }
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    let task_addr = RdramAddr::from_offset(TASK);
    let initial_header = OsTaskHeader {
        task_type: M_GFXTASK,
        ucode_data: 0x8000_0000 | ORIGINAL,
        ucode_data_size: ORIGINAL_BYTES.len() as u32,
        yield_data_ptr: 0xA000_0000 | YIELD,
        yield_data_size: YIELD_BYTES.len() as u32,
        ..Default::default()
    };
    let original = unsafe {
        task_microcode_data_identity(
            rdram.as_mut_ptr(),
            task_addr,
            initial_header.ucode_data,
            initial_header.ucode_data_size,
        )
    };
    with_host(|host| {
        host.rsp_task_lineages.insert(
            task_addr.offset(),
            RspTaskLineage {
                admission_generation: RspTaskAdmissionGeneration::first(),
                original_header: initial_header,
                data_identity: Some(original),
                phase: RspTaskLineagePhase::ResumeAuthorized,
            },
        );
        host.next_rsp_task_admission_generation =
            RspTaskAdmissionGeneration(NonZeroU64::new(2).unwrap());
    });

    let resumed_header = OsTaskHeader {
        flags: fn64_runtime::OS_TASK_YIELDED,
        ucode_data: initial_header.yield_data_ptr,
        ucode_data_size: initial_header.yield_data_size,
        ..initial_header
    };
    let resumed = loaded_rsp_task_from_header(task_addr, resumed_header);
    assert_eq!(resumed.resumed_data_identity, Some(original));
    assert_eq!(
        crate::host_evidence_snapshot().rsp_task_lineages[0].phase,
        RspTaskLineagePhaseEvidenceSnapshot::ResumeAuthorized
    );
    let yield_sha256: [u8; 32] = Sha256::digest(YIELD_BYTES).into();
    assert_ne!(
        resumed
            .resumed_data_identity
            .expect("yielded load retains data identity")
            .sha256,
        yield_sha256
    );

    retain_loaded_rsp_task(resumed);
    let resumed_load = crate::host_evidence_snapshot();
    assert_eq!(
        resumed_load.rsp_task_lineages[0].phase,
        RspTaskLineagePhaseEvidenceSnapshot::ResumeLoaded
    );
    assert_eq!(resumed_load.rsp_task_lineages[0].admission_generation, 2);
    assert_eq!(
        resumed_load
            .loaded_rsp_task
            .expect("yielded reload token")
            .admission_generation,
        2
    );
    assert_eq!(resumed_load.next_rsp_task_admission_generation, 3);
    let replay =
        std::panic::catch_unwind(|| loaded_rsp_task_from_header(task_addr, resumed_header))
            .unwrap_err();
    let replay_message = panic_message(replay.as_ref());
    assert!(replay_message.contains("has no unused resume authorization"));

    let loaded = take_loaded_rsp_task(task_addr);
    retain_started_rsp_task_lineage(loaded, Some(original));
    assert_eq!(
        crate::host_evidence_snapshot().rsp_task_lineages[0].phase,
        RspTaskLineagePhaseEvidenceSnapshot::Running
    );

    crate::load_rom(Vec::new());
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        loaded_rsp_task_from_header(task_addr, resumed_header)
    }))
    .unwrap_err();
    let message = panic_message(panic.as_ref());
    assert!(message.contains("yielded RSP task 0x00000040 has no retained task lineage"));
}

#[test]
fn rom_reset_invalidates_unconsumed_loaded_task_authority() {
    let task_addr = RdramAddr::from_offset(0x40);
    retain_loaded_rsp_task(PendingLoadedRspTask {
        task_addr,
        header: OsTaskHeader {
            task_type: M_GFXTASK,
            ..Default::default()
        },
        resumed_data_identity: None,
    });
    crate::load_rom(Vec::new());

    let panic = std::panic::catch_unwind(|| take_loaded_rsp_task(task_addr)).unwrap_err();
    let message = panic_message(panic.as_ref());
    assert!(message.contains("has no unconsumed osSpTaskLoad admission"));
    assert!(crate::host_evidence_snapshot().rsp_task_lineages.is_empty());
}

#[test]
fn loading_one_suspended_task_preserves_other_resume_authorizations() {
    crate::load_rom(Vec::new());
    let original = |yield_data_ptr| OsTaskHeader {
        yield_data_ptr,
        yield_data_size: 0x40,
        ..Default::default()
    };
    let first_addr = RdramAddr::from_offset(0x40);
    let second_addr = RdramAddr::from_offset(0x80);
    let first = RspTaskLineage {
        admission_generation: RspTaskAdmissionGeneration::first(),
        original_header: original(0x180),
        data_identity: None,
        phase: RspTaskLineagePhase::ResumeAuthorized,
    };
    let second = RspTaskLineage {
        admission_generation: RspTaskAdmissionGeneration(NonZeroU64::new(2).unwrap()),
        original_header: original(0x1c0),
        data_identity: None,
        phase: RspTaskLineagePhase::ResumeAuthorized,
    };
    with_host(|host| {
        host.rsp_task_lineages.insert(first_addr.offset(), first);
        host.rsp_task_lineages.insert(second_addr.offset(), second);
    });

    let loaded = loaded_rsp_task_from_header(first_addr, first.yielded_header());
    retain_loaded_rsp_task(loaded);
    let snapshot = crate::host_evidence_snapshot();
    assert_eq!(snapshot.rsp_task_lineages.len(), 2);
    assert_eq!(
        snapshot.rsp_task_lineages[0].phase,
        RspTaskLineagePhaseEvidenceSnapshot::ResumeLoaded
    );
    assert_eq!(
        snapshot.rsp_task_lineages[1].phase,
        RspTaskLineagePhaseEvidenceSnapshot::ResumeAuthorized
    );

    let loaded = take_loaded_rsp_task(first_addr);
    retain_started_rsp_task_lineage(loaded, None);
    retire_running_rsp_task_lineage(first_addr, "multiple-suspended test completion");
    let snapshot = crate::host_evidence_snapshot();
    assert_eq!(snapshot.rsp_task_lineages.len(), 1);
    assert_eq!(
        snapshot.rsp_task_lineages[0].task_offset,
        second_addr.offset()
    );
    assert_eq!(
        snapshot.rsp_task_lineages[0].phase,
        RspTaskLineagePhaseEvidenceSnapshot::ResumeAuthorized
    );
}

#[test]
fn fresh_load_reuse_cancels_same_address_resume_authorization() {
    crate::load_rom(Vec::new());
    let task_addr = RdramAddr::from_offset(0x40);
    with_host(|host| {
        host.rsp_task_lineages.insert(
            task_addr.offset(),
            RspTaskLineage {
                admission_generation: RspTaskAdmissionGeneration::first(),
                original_header: OsTaskHeader {
                    yield_data_ptr: 0x180,
                    yield_data_size: 0x40,
                    ..Default::default()
                },
                data_identity: None,
                phase: RspTaskLineagePhase::ResumeAuthorized,
            },
        );
    });

    retain_loaded_rsp_task(PendingLoadedRspTask {
        task_addr,
        header: OsTaskHeader::default(),
        resumed_data_identity: None,
    });

    assert!(crate::host_evidence_snapshot().rsp_task_lineages.is_empty());
}

#[test]
fn microcode_data_capture_rejects_out_of_bounds_task_range() {
    crate::load_rom(Vec::new());
    let mut rdram = vec![0u8; 0x100];
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    let header = OsTaskHeader {
        task_type: M_GFXTASK,
        ucode_data: 0x8000_00ff,
        ucode_data_size: 2,
        ..Default::default()
    };
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        task_microcode_data_identity(
            rdram.as_mut_ptr(),
            RdramAddr::from_offset(0x40),
            header.ucode_data,
            header.ucode_data_size,
        )
    }))
    .unwrap_err();
    let message = panic_message(panic.as_ref());
    assert!(message.contains("microcode-data range [0x000000ff, 0x00000101)"));
    assert!(message.contains("registered allocation length 0x100"));
}

#[test]
fn microcode_data_capture_uses_sp_dram_addr_high_alias() {
    const DATA: u32 = 0x81;
    const BYTES: [u8; 5] = [0x10, 0x32, 0x54, 0x76, 0x98];
    crate::load_rom(Vec::new());
    let mut rdram = vec![0u8; 0x100];
    {
        let mut view = fn64_runtime::RdramViewMut::from_storage(&mut rdram);
        for (offset, byte) in BYTES.into_iter().enumerate() {
            view.write_u8(RdramAddr::from_offset(DATA + offset as u32), byte);
        }
    }
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });

    let identity = unsafe {
        task_microcode_data_identity(
            rdram.as_mut_ptr(),
            RdramAddr::from_offset(0x40),
            0xab00_0000 | DATA,
            BYTES.len() as u32,
        )
    };

    assert_eq!(identity.addr, RdramAddr::from_offset(DATA));
    let expected_sha256: [u8; 32] = Sha256::digest(BYTES).into();
    assert_eq!(identity.sha256, expected_sha256);
}

#[test]
fn microcode_data_capture_rejects_sparse_host_bytes_beyond_physical_rdram() {
    crate::load_rom(Vec::new());
    let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE + 0x100];
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });

    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        task_microcode_data_identity(
            rdram.as_mut_ptr(),
            RdramAddr::from_offset(0x40),
            fn64_runtime::rdram::DEFAULT_RDRAM_SIZE as u32 - 1,
            2,
        )
    }))
    .unwrap_err();
    let message = panic_message(panic.as_ref());
    assert!(message.contains("microcode-data range [0x007fffff, 0x00800001)"));
    assert!(message.contains("exceeds physical RDRAM length 0x800000"));
}

#[test]
fn text_only_backend_identity_cannot_set_a_microcode_pair_family() {
    struct TextOnlyBackend {
        admitted: [u8; fn64_runtime::RSP_MEMORY_BANK_SIZE],
    }

    impl RenderBackend for TextOnlyBackend {
        fn create(&mut self, _cfg: &RenderConfig) -> Result<(), RenderError> {
            Ok(())
        }

        no_rust_hidden_sidecar!();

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
            _request: fn64_render::PresentRequest<'_>,
        ) -> Result<(), RenderError> {
            Ok(())
        }

        fn resize(&mut self, _w: u32, _h: u32) {}

        fn identify_microcode(
            &self,
            imem: &[u8; fn64_runtime::RSP_MEMORY_BANK_SIZE],
        ) -> Option<UcodeId> {
            (imem == &self.admitted).then_some(UcodeId::F3dex2)
        }

        fn supported_ucodes(&self) -> &[UcodeId] {
            &[]
        }
    }

    impl RawDpcBackend for TextOnlyBackend {}

    impl SettingsSink for TextOnlyBackend {}

    let admitted = [0x5a; fn64_runtime::RSP_MEMORY_BANK_SIZE];
    let backend = TextOnlyBackend { admitted };
    assert_eq!(backend.identify_microcode(&admitted), Some(UcodeId::F3dex2));
    set_render_backend(Box::new(backend), fn64_runtime::rdram::DEFAULT_RDRAM_SIZE);
    assert_eq!(
        identify_microcode_pair(
            &admitted,
            TaskMicrocodeDataIdentity {
                addr: RdramAddr::from_offset(0x100),
                size: 3,
                sha256: Sha256::digest([1, 2, 3]).into(),
            },
            None,
        ),
        None
    );
}

#[test]
fn pinned_family_authority_fills_absent_backend_identity_and_rejects_conflict() {
    let imem = [0x5a; fn64_runtime::RSP_MEMORY_BANK_SIZE];
    let data = TaskMicrocodeDataIdentity {
        addr: RdramAddr::from_offset(0x100),
        size: 3,
        sha256: Sha256::digest([1, 2, 3]).into(),
    };
    set_render_backend(
        Box::new(StatusRenderBackend(FrameStatus::Complete)),
        fn64_runtime::rdram::DEFAULT_RDRAM_SIZE,
    );
    assert_eq!(
        identify_microcode_pair(&imem, data, Some(UcodeId::F3dzex2)),
        Some(UcodeId::F3dzex2)
    );

    set_render_backend(
        Box::new(ExactIdentityBackend {
            admitted: imem,
            admitted_data: fn64_render::MicrocodeDataImageIdentity {
                bytes: data.size,
                sha256: data.sha256,
            },
            family: UcodeId::F3dex2,
        }),
        fn64_runtime::rdram::DEFAULT_RDRAM_SIZE,
    );
    let panic =
        std::panic::catch_unwind(|| identify_microcode_pair(&imem, data, Some(UcodeId::F3dzex2)))
            .unwrap_err();
    assert!(panic_message(panic.as_ref()).contains("backend pair catalog claimed F3dex2"));
}

#[test]
fn lle_microcode_recognition_requires_the_backends_exact_text_data_pair() {
    const HEADER: usize = 0x40;
    const IMAGE: usize = 0x100;
    crate::load_rom(Vec::new());
    let mut rdram = vec![0u8; 0x200];
    for (field, value) in [
        (0x00, fn64_runtime::M_GFXTASK),
        (0x08, 0x8000_0000 | IMAGE as u32),
        (0x0c, 12),
        (0x10, 0xA000_0000 | IMAGE as u32),
        (0x14, 12),
    ] {
        rdram[HEADER + field..HEADER + field + 4].copy_from_slice(&value.to_ne_bytes());
    }
    for (index, word) in [0x2408_4321u32, 0xac08_0100, 0x0000_000d]
        .into_iter()
        .enumerate()
    {
        let offset = IMAGE + index * 4;
        rdram[offset..offset + 4].copy_from_slice(&word.to_ne_bytes());
    }
    prepare_renderer_rdram(&mut rdram);
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    let mut ctx = ctx_zeroed();
    ctx.r4 = 0x8000_0000 + HEADER as u64;
    unsafe { osSpTaskLoad_recomp(rdram.as_mut_ptr(), &mut ctx) };
    let (admitted, imem_generation) = with_host(|host| {
        let memory = host.device_fabric.rsp_memory();
        (
            *memory.bank(fn64_runtime::RspMemoryBank::Imem),
            memory.imem_generation(),
        )
    });
    let expected_digest = imem_sha256(&admitted);
    let expected_at = Cycles::new(sim_time());
    set_render_backend_with_policy(
        Box::new(ExactIdentityBackend {
            admitted,
            admitted_data: fn64_render::MicrocodeDataImageIdentity {
                bytes: 0,
                sha256: Sha256::digest([]).into(),
            },
            family: UcodeId::F3dzex2,
        }),
        rdram.len(),
        GraphicsTaskExecutionPolicy::LleAccuracy,
    );

    unsafe { osSpTaskStartGo_recomp(rdram.as_mut_ptr(), &mut ctx) };

    assert_eq!(
        copy_rsp_rdp_observations(),
        vec![RspRdpObservationEvent {
            at: expected_at,
            kind: RspRdpObservationKind::MicrocodeRecognition {
                task_addr: RdramAddr::from_offset(HEADER as u32),
                imem_generation,
                text_sha256: expected_digest,
                data_addr: RdramAddr::from_offset(0),
                data_size: 0,
                data_sha256: Sha256::digest([]).into(),
                family: Some(UcodeId::F3dzex2),
            },
        }]
    );
}

#[test]
fn graphics_hle_unsupported_fallback_records_then_replays_untouched_ucode_through_lle() {
    const HEADER: usize = 0x40;
    let mut rdram = vec![0u8; 0x200];
    rdram[HEADER..HEADER + 4].copy_from_slice(&fn64_runtime::M_GFXTASK.to_ne_bytes());
    let mut ctx = ctx_zeroed();
    ctx.r4 = 0x8000_0000 + HEADER as u64;
    admit_synthetic_hle_task(&mut rdram, HEADER, &mut ctx);
    let ucode_off =
        u32::from_ne_bytes(rdram[HEADER + 0x10..HEADER + 0x14].try_into().unwrap()) as usize;
    for (index, word) in [0x2405_5678u32, 0xac07_0100].into_iter().enumerate() {
        let offset = ucode_off + index * 4;
        rdram[offset..offset + 4].copy_from_slice(&word.to_ne_bytes());
    }
    with_host(|host| {
        host.device_fabric
            .rsp_memory_mut()
            .write_word(
                fn64_runtime::RspMemAddr::from_parts(fn64_runtime::RspMemoryBank::Imem, 0x88),
                0x0000_000d,
            )
            .unwrap();
    });
    prepare_renderer_rdram(&mut rdram);
    set_render_backend(
        Box::new(StatusRenderBackend(FrameStatus::NeedsLle {
            ucode_sha256: [0; 32],
        })),
        rdram.len(),
    );
    fn64_runtime::arm_unsupported_events(None).unwrap();

    unsafe { osSpTaskStartGo_recomp(rdram.as_mut_ptr(), &mut ctx) };

    let unsupported = fn64_runtime::copy_unsupported_events();
    assert_eq!(unsupported.len(), 1);
    assert!(unsupported[0].operation.starts_with("render.hle-ucode."));
    assert_eq!(
        unsupported[0].disposition,
        fn64_runtime::UnsupportedDisposition::NeedsLle
    );
    assert_eq!(unsupported[0].guest_cycle, Some(fn64_runtime::Cycles::ZERO));

    with_host(|host| {
        let fabric = &host.device_fabric;
        assert_eq!(
            fabric
                .rsp_memory()
                .read_word(fn64_runtime::RspMemAddr::from_parts(
                    fn64_runtime::RspMemoryBank::Dmem,
                    0x100,
                ))
                .unwrap(),
            0x0000_7777,
            "LLE fallback must retain the rspboot jump-delay scalar register state"
        );
        assert_eq!(fabric.sp_pc(), 0x8c);
        assert!(
            fabric.snapshot().sp_busy,
            "the LLE BREAK schedules externally visible SP completion"
        );
    });
}

#[test]
fn graphics_lle_accuracy_policy_forwards_raw_dpc_without_hle_dispatch() {
    use std::cell::RefCell;
    use std::rc::Rc;

    crate::load_rom(Vec::new());

    type DpcCall = (u32, u32, u32, u32);
    struct LleDpcBackend {
        hle_calls: Rc<Cell<u32>>,
        dpc_calls: Rc<RefCell<Vec<DpcCall>>>,
    }

    impl RenderBackend for LleDpcBackend {
        fn create(&mut self, _cfg: &RenderConfig) -> Result<(), RenderError> {
            Ok(())
        }

        no_rust_hidden_sidecar!();

        fn process_task(
            &mut self,
            _rdram: &mut [u8],
            _rsp_memory: &mut fn64_runtime::RspMemory,
            _task: &fn64_render::OsTask,
            _output_addr: u32,
        ) -> Result<FrameStatus, RenderError> {
            self.hle_calls.set(self.hle_calls.get() + 1);
            Ok(FrameStatus::Complete)
        }

        fn present(
            &mut self,
            _request: fn64_render::PresentRequest<'_>,
        ) -> Result<(), RenderError> {
            Ok(())
        }

        fn resize(&mut self, _w: u32, _h: u32) {}

        fn last_dp_full_sync(&self) -> fn64_render::DpFullSyncStatus {
            fn64_render::DpFullSyncStatus::Reached
        }

        fn supported_ucodes(&self) -> &[UcodeId] {
            &[]
        }
    }

    impl RawDpcBackend for LleDpcBackend {
        fn process_rdp_commands(
            &mut self,
            rdram: &mut [u8],
            start: u32,
            end: u32,
            output_addr: u32,
            _wait_for_completion: bool,
        ) -> Result<FrameStatus, RenderError> {
            let first = fn64_runtime::RdramView::from_storage(rdram)
                .read_u32(fn64_runtime::RdramAddr::from_offset(start));
            self.dpc_calls
                .borrow_mut()
                .push((start, end, output_addr, first));
            Ok(FrameStatus::Complete)
        }
    }

    impl SettingsSink for LleDpcBackend {}

    const HEADER: usize = 0x40;
    const DPC_START: u32 = 0x180;
    const DPC_END: u32 = 0x188;
    const VI_OUTPUT: u32 = 0x100;
    const MICROCODE_DATA: u32 = 0x1a1;
    const MICROCODE_DATA_BYTES: [u8; 5] = [0x13, 0x57, 0x9b, 0xdf, 0x24];
    let mtc0 = |rt: u32, rd: u32| (0x10 << 26) | (0x04 << 21) | (rt << 16) | (rd << 11);
    let mut rdram = vec![0u8; 0x200];
    rdram[DPC_START as usize..DPC_START as usize + 4]
        .copy_from_slice(&0xe900_0000u32.to_ne_bytes());
    rdram[DPC_START as usize + 4..DPC_END as usize].copy_from_slice(&0u32.to_ne_bytes());
    rdram[HEADER..HEADER + 4].copy_from_slice(&fn64_runtime::M_GFXTASK.to_ne_bytes());
    rdram[HEADER + 0x18..HEADER + 0x1c]
        .copy_from_slice(&(0xA000_0000 | MICROCODE_DATA).to_ne_bytes());
    rdram[HEADER + 0x1c..HEADER + 0x20]
        .copy_from_slice(&(MICROCODE_DATA_BYTES.len() as u32).to_ne_bytes());
    {
        let mut view = fn64_runtime::RdramViewMut::from_storage(&mut rdram);
        for (offset, byte) in MICROCODE_DATA_BYTES.into_iter().enumerate() {
            view.write_u8(RdramAddr::from_offset(MICROCODE_DATA + offset as u32), byte);
        }
    }
    let mut ctx = ctx_zeroed();
    ctx.r4 = 0x8000_0000 + HEADER as u64;
    admit_synthetic_hle_task(&mut rdram, HEADER, &mut ctx);
    let ucode_off =
        u32::from_ne_bytes(rdram[HEADER + 0x10..HEADER + 0x14].try_into().unwrap()) as usize;
    for (index, word) in [0x2402_0000 | DPC_START, mtc0(2, 8)]
        .into_iter()
        .enumerate()
    {
        let offset = ucode_off + index * 4;
        rdram[offset..offset + 4].copy_from_slice(&word.to_ne_bytes());
    }
    with_host(|host| {
        let memory = host.device_fabric.rsp_memory_mut();
        for (offset, word) in [
            (0x88, 0x2403_0000 | DPC_END),
            (0x8c, mtc0(3, 9)),
            (0x90, 0x0000_000d),
        ] {
            memory
                .write_word(
                    fn64_runtime::RspMemAddr::from_parts(fn64_runtime::RspMemoryBank::Imem, offset),
                    word,
                )
                .unwrap();
        }
    });
    let submissions = Rc::new(RefCell::new(Vec::new()));
    let hle_calls = Rc::new(Cell::new(0));
    prepare_renderer_rdram(&mut rdram);
    set_render_backend_with_policy(
        Box::new(LleDpcBackend {
            hle_calls: Rc::clone(&hle_calls),
            dpc_calls: Rc::clone(&submissions),
        }),
        rdram.len(),
        GraphicsTaskExecutionPolicy::LleAccuracy,
    );
    let mut vi_ctx = ctx_zeroed();
    vi_ctx.r4 = u64::from(0x8000_0000 | VI_OUTPUT);
    unsafe { crate::vi::osViSwapBuffer_recomp(rdram.as_mut_ptr(), &mut vi_ctx) };

    unsafe { osSpTaskStartGo_recomp(rdram.as_mut_ptr(), &mut ctx) };

    let submissions = submissions.borrow();
    assert_eq!(
        hle_calls.get(),
        0,
        "LLE accuracy policy must not offer graphics microcode to HLE"
    );
    assert_eq!(submissions.len(), 1);
    let (start, end, output, first) = submissions[0];
    assert_eq!(end - start, DPC_END - DPC_START);
    assert_eq!(output, VI_OUTPUT);
    assert_eq!(first, 0xe900_0000);
    with_host(|host| {
        let snapshot = host.device_fabric.snapshot();
        assert!(snapshot.sp_busy);
        assert!(snapshot.dp_busy);
    });
    let observations = copy_rsp_rdp_observations();
    assert_eq!(observations.len(), 3);
    let microcode_data_sha256: [u8; 32] = Sha256::digest(MICROCODE_DATA_BYTES).into();
    let replacement_generation = match &observations[0].kind {
        RspRdpObservationKind::ImemReplacementCommitted {
            task_addr,
            imem_generation,
            ..
        } => {
            assert_eq!(*task_addr, RdramAddr::from_offset(HEADER as u32));
            *imem_generation
        }
        ref other => panic!("expected rspboot replacement first, got {other:?}"),
    };
    assert!(matches!(
        &observations[1].kind,
        RspRdpObservationKind::MicrocodeRecognition {
            task_addr,
            imem_generation,
            data_addr,
            data_size,
            data_sha256,
            family: None,
            ..
        } if *task_addr == RdramAddr::from_offset(HEADER as u32)
            && *imem_generation == replacement_generation
            && *data_addr == RdramAddr::from_offset(MICROCODE_DATA)
            && *data_size == MICROCODE_DATA_BYTES.len() as u32
            && *data_sha256 == microcode_data_sha256
    ));
    assert_eq!(
        observations[2].kind,
        RspRdpObservationKind::DramDpcCommitted {
            start: DPC_START,
            end: DPC_END,
            command_sha256: canonical_rdp_words_sha256(&[0xe900_0000, 0]),
        }
    );
}

#[test]
fn graphics_hle_optimized_policy_remains_explicitly_selectable() {
    use std::rc::Rc;

    struct CountingHleBackend(Rc<Cell<u32>>);

    impl RenderBackend for CountingHleBackend {
        fn create(&mut self, _cfg: &RenderConfig) -> Result<(), RenderError> {
            Ok(())
        }

        no_rust_hidden_sidecar!();

        fn process_task(
            &mut self,
            _rdram: &mut [u8],
            _rsp_memory: &mut fn64_runtime::RspMemory,
            _task: &fn64_render::OsTask,
            _output_addr: u32,
        ) -> Result<FrameStatus, RenderError> {
            self.0.set(self.0.get() + 1);
            Ok(FrameStatus::Complete)
        }

        fn present(
            &mut self,
            _request: fn64_render::PresentRequest<'_>,
        ) -> Result<(), RenderError> {
            Ok(())
        }

        fn resize(&mut self, _w: u32, _h: u32) {}

        fn last_dp_full_sync(&self) -> fn64_render::DpFullSyncStatus {
            fn64_render::DpFullSyncStatus::NotReached
        }

        fn supported_ucodes(&self) -> &[UcodeId] {
            &[]
        }
    }

    impl RawDpcBackend for CountingHleBackend {}

    impl SettingsSink for CountingHleBackend {}

    const HEADER: usize = 0x40;
    let mut rdram = vec![0u8; 0x200];
    rdram[HEADER..HEADER + 4].copy_from_slice(&fn64_runtime::M_GFXTASK.to_ne_bytes());
    let mut ctx = ctx_zeroed();
    ctx.r4 = 0x8000_0000 + HEADER as u64;
    admit_synthetic_hle_task(&mut rdram, HEADER, &mut ctx);
    let ucode_off =
        u32::from_ne_bytes(rdram[HEADER + 0x10..HEADER + 0x14].try_into().unwrap()) as usize;
    for (index, word) in [0x2405_5678u32, 0xac05_0100].into_iter().enumerate() {
        let offset = ucode_off + index * 4;
        rdram[offset..offset + 4].copy_from_slice(&word.to_ne_bytes());
    }
    let calls = Rc::new(Cell::new(0));
    prepare_renderer_rdram(&mut rdram);
    set_render_backend_with_policy(
        Box::new(CountingHleBackend(Rc::clone(&calls))),
        rdram.len(),
        GraphicsTaskExecutionPolicy::HleOptimized,
    );

    unsafe { osSpTaskStartGo_recomp(rdram.as_mut_ptr(), &mut ctx) };

    assert_eq!(calls.get(), 1);
    with_host(|host| {
        let snapshot = host.device_fabric.snapshot();
        assert!(snapshot.sp_busy);
        assert!(
            !snapshot.dp_busy,
            "an HLE graphics task without FullSync must schedule SP only"
        );
        assert_eq!(
            host.device_fabric
                .rsp_memory()
                .read_word(fn64_runtime::RspMemAddr::from_parts(
                    fn64_runtime::RspMemoryBank::Dmem,
                    0x100,
                ))
                .unwrap(),
            0,
            "optimized HLE must retain the loaded ucode behind its backend boundary"
        );
    });
}

#[test]
fn unknown_task_lle_executes_persistent_imem_through_break() {
    let mut rdram = vec![0u8; 0x1000];
    let task_addr = RdramAddr::from_offset(0);
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
        let program = [0x2402_1234u32, 0xAC02_0100, 0x0000_000D];
        let bytes: Vec<u8> = program.into_iter().flat_map(u32::to_be_bytes).collect();
        host.device_fabric
            .rsp_memory_mut()
            .write_bytes(
                fn64_runtime::RspMemAddr::from_parts(fn64_runtime::RspMemoryBank::Imem, 0),
                &bytes,
            )
            .unwrap();
    });
    install_running_task_lineage(task_addr, RspTaskAdmissionGeneration::first());

    let result = unsafe {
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

    assert_eq!(
        result,
        LleTaskResult {
            signal_writes: Vec::new(),
            yield_response: fn64_runtime::SpYieldResponse::RunsToCompletion,
            steps: 3,
            rsp_cycles: 3,
            stop: RspStop::Break,
            dp_full_sync: fn64_render::DpFullSyncStatus::NotReached,
            pending_raw_dpc_task_batch: None,
        }
    );
    with_host(|host| {
        assert_eq!(
            host.device_fabric
                .rsp_memory()
                .read_word(fn64_runtime::RspMemAddr::from_parts(
                    fn64_runtime::RspMemoryBank::Dmem,
                    0x100,
                ))
                .unwrap(),
            0x0000_1234
        );
        assert_eq!(
            host.device_fabric.sp_status()
                & (fn64_runtime::SP_STATUS_HALT | fn64_runtime::SP_STATUS_BROKE),
            fn64_runtime::SP_STATUS_HALT | fn64_runtime::SP_STATUS_BROKE
        );
    });
}

#[test]
fn os_sp_task_start_go_routes_unknown_task_through_lle() {
    const HEADER: usize = 0x40;
    let mut rdram = vec![0u8; 0x1000];
    // task_type zero is intentionally not one of the exact HLE selectors.
    rdram[HEADER..HEADER + 4].copy_from_slice(&0u32.to_ne_bytes());
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
        let program = [0x2402_3456u32, 0xAC02_0108, 0x0000_000D];
        let bytes: Vec<u8> = program.into_iter().flat_map(u32::to_be_bytes).collect();
        host.device_fabric
            .rsp_memory_mut()
            .write_bytes(
                fn64_runtime::RspMemAddr::from_parts(fn64_runtime::RspMemoryBank::Imem, 0),
                &bytes,
            )
            .unwrap();
    });
    let mut ctx = ctx_zeroed();
    ctx.r4 = 0x8000_0000 + HEADER as u64;
    retain_loaded_rsp_task(PendingLoadedRspTask {
        task_addr: RdramAddr::from_offset(HEADER as u32),
        header: OsTaskHeader::default(),
        resumed_data_identity: None,
    });

    unsafe { osSpTaskStartGo_recomp(rdram.as_mut_ptr(), &mut ctx) };

    with_host(|host| {
        let fabric = &host.device_fabric;
        assert_eq!(
            fabric
                .rsp_memory()
                .read_word(fn64_runtime::RspMemAddr::from_parts(
                    fn64_runtime::RspMemoryBank::Dmem,
                    0x108,
                ))
                .unwrap(),
            0x0000_3456
        );
        assert!(
            fabric.snapshot().sp_busy,
            "LLE BREAK schedules externally visible SP completion"
        );
    });
    let starts = crate::rsp_task_starts();
    assert_eq!(
        starts.shim,
        fn64_runtime::TaskStartCounts {
            gfx: 0,
            audio: 0,
            other: 1
        },
        "the shim start is counted once, under its unknown type"
    );
    assert_eq!(
        starts.raw_kick,
        fn64_runtime::TaskStartCounts::default(),
        "a shim start must not also count as a raw kick"
    );
}

#[test]
fn raw_sp_status_clear_halt_runs_the_rsp_without_the_task_shim() {
    // The raw-MMIO analogue of
    // `os_sp_task_start_go_routes_unknown_task_through_lle`: same IMEM
    // program, same expected DMEM result, but no OSTask, no shim call, and
    // no admitted lineage -- only SP_PC, IMEM, and a SP_STATUS write that
    // clears HALT. A guest running its own libultra kicks the RSP exactly
    // this way, which is why an unknown ROM does not need `osSpTaskStartGo`
    // identified to drive the RSP.
    let mut rdram = vec![0u8; 0x1000];
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
        let program = [0x2402_3456u32, 0xAC02_0108, 0x0000_000D];
        let bytes: Vec<u8> = program.into_iter().flat_map(u32::to_be_bytes).collect();
        host.device_fabric
            .rsp_memory_mut()
            .write_bytes(
                fn64_runtime::RspMemAddr::from_parts(fn64_runtime::RspMemoryBank::Imem, 0),
                &bytes,
            )
            .unwrap();
        assert!(
            host.rsp_task_lineages.is_empty(),
            "the raw kick path must not depend on any admitted task lineage"
        );
    });
    crate::pi::set_live_sp_pc(0);

    // SP_STATUS bit 0 is clear-halt. The device is halted out of reset, so
    // this is the starting edge.
    assert!(crate::pi::write_live_device_mmio(
        0xFFFF_FFFF_A404_0010,
        1 << 0
    ));

    with_host(|host| {
        let fabric = &host.device_fabric;
        assert_eq!(
            fabric
                .rsp_memory()
                .read_word(fn64_runtime::RspMemAddr::from_parts(
                    fn64_runtime::RspMemoryBank::Dmem,
                    0x108,
                ))
                .unwrap(),
            0x0000_3456,
            "the raw kick executed the IMEM program and its store landed"
        );
        assert_eq!(
            fabric.sp_pc(),
            0x00c,
            "a kick that leaves SP_PC alone continues after the BREAK"
        );
        assert!(
            fabric.snapshot().sp_busy,
            "raw kick BREAK schedules externally visible SP completion"
        );
        assert!(
            host.rsp_task_lineages.is_empty(),
            "a raw kick must never fabricate a task lineage"
        );
    });
}

/// Raw-kick `rdram`, DMEM `0xfc0` holding an `OSTask` whose type word is
/// `task_type`, and IMEM holding a program that overwrites that word with
/// `0x3456` before BREAK, so only a pre-run read sees `task_type`; then clear
/// HALT through raw `SP_STATUS` MMIO.
fn raw_kick_with_dmem_task_type(rdram: &mut [u8], task_type: u32) {
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
        let program = [0x2402_3456u32, 0xAC02_0FC0, 0x0000_000D];
        let bytes: Vec<u8> = program.into_iter().flat_map(u32::to_be_bytes).collect();
        let memory = host.device_fabric.rsp_memory_mut();
        memory
            .write_bytes(
                fn64_runtime::RspMemAddr::from_parts(fn64_runtime::RspMemoryBank::Imem, 0),
                &bytes,
            )
            .unwrap();
        memory
            .write_word(
                fn64_runtime::RspMemAddr::from_parts(
                    fn64_runtime::RspMemoryBank::Dmem,
                    fn64_runtime::OS_TASK_DMEM_OFFSET as u16,
                ),
                task_type,
            )
            .unwrap();
    });
    crate::pi::set_live_sp_pc(0);
    assert!(crate::pi::write_live_device_mmio(
        0xFFFF_FFFF_A404_0010,
        1 << 0
    ));
}

#[test]
fn raw_kick_counts_as_a_started_graphics_run_from_the_dmem_ostask() {
    // #363: a guest running its own libultra loads and kicks the RSP without
    // either task shim. Admission counts stay at zero, which is true; the
    // run must still be counted as a started graphics task.
    let mut rdram = vec![0u8; 0x1000];
    raw_kick_with_dmem_task_type(&mut rdram, fn64_runtime::M_GFXTASK);
    with_host(|host| {
        assert_eq!(
            host.device_fabric
                .rsp_memory()
                .read_word(fn64_runtime::RspMemAddr::from_parts(
                    fn64_runtime::RspMemoryBank::Dmem,
                    fn64_runtime::OS_TASK_DMEM_OFFSET as u16,
                ))
                .unwrap(),
            0x3456,
            "the program ran and overwrote the task type after classification"
        );
    });

    let starts = crate::rsp_task_starts();
    assert_eq!(
        starts.raw_kick,
        fn64_runtime::TaskStartCounts {
            gfx: 1,
            audio: 0,
            other: 0
        }
    );
    assert_eq!(starts.shim, fn64_runtime::TaskStartCounts::default());
    assert_eq!(starts.gfx(), 1);
    assert_eq!(
        crate::task_counts(),
        (1, 0),
        "an unadmitted raw kick is a submitted graphics task"
    );
}

#[test]
fn raw_kick_of_a_shim_loaded_task_is_not_counted_twice() {
    // A ROM may bind the osSpTaskLoad shim yet kick from its own
    // osSpTaskStartGo: the load already counted the task.
    let mut rdram = vec![0u8; 0x1000];
    with_executor(|exec| {
        exec.admit_task(OsTaskHeader {
            task_type: fn64_runtime::M_GFXTASK,
            ..Default::default()
        })
    });
    retain_loaded_rsp_task(PendingLoadedRspTask {
        task_addr: RdramAddr::from_offset(0x40),
        header: OsTaskHeader {
            task_type: fn64_runtime::M_GFXTASK,
            ..Default::default()
        },
        resumed_data_identity: None,
    });
    raw_kick_with_dmem_task_type(&mut rdram, fn64_runtime::M_GFXTASK);

    assert_eq!(crate::task_counts(), (1, 0));
    assert_eq!(crate::rsp_task_starts().raw_kick.gfx, 1);
}

#[test]
fn a_stale_shim_token_for_another_image_does_not_hide_a_raw_submission() {
    // A shim-loaded audio task the guest kicked itself leaves its token behind;
    // a later raw-loaded graphics task is a new submission.
    let mut rdram = vec![0u8; 0x1000];
    retain_loaded_rsp_task(PendingLoadedRspTask {
        task_addr: RdramAddr::from_offset(0x40),
        header: OsTaskHeader {
            task_type: fn64_runtime::M_AUDTASK,
            ..Default::default()
        },
        resumed_data_identity: None,
    });
    raw_kick_with_dmem_task_type(&mut rdram, fn64_runtime::M_GFXTASK);

    assert_eq!(crate::task_counts(), (1, 0));
}

#[test]
fn shim_start_counts_only_when_the_start_returns_without_panicking() {
    let header = OsTaskHeader {
        task_type: fn64_runtime::M_GFXTASK,
        ..Default::default()
    };
    let rejected = std::panic::catch_unwind(|| {
        let _count = CountShimStartOnSuccess::arm(true, header);
        panic!("interpreter rejected the task before its first instruction");
    });
    assert!(rejected.is_err());
    assert_eq!(crate::rsp_task_starts().shim.gfx, 0);

    drop(CountShimStartOnSuccess::arm(true, header));
    assert_eq!(crate::rsp_task_starts().shim.gfx, 1);
}

#[test]
fn an_unarmed_shim_start_guard_counts_nothing() {
    let header = OsTaskHeader {
        task_type: fn64_runtime::M_AUDTASK,
        ..Default::default()
    };
    assert!(CountShimStartOnSuccess::arm(false, header).is_none());
    assert_eq!(
        crate::rsp_task_starts().shim,
        fn64_runtime::TaskStartCounts::default()
    );
}

#[test]
fn raw_kick_with_an_unknown_dmem_task_type_is_counted_as_other() {
    let mut rdram = vec![0u8; 0x1000];
    raw_kick_with_dmem_task_type(&mut rdram, 0x1234_5678);

    let starts = crate::rsp_task_starts();
    assert_eq!(
        starts.raw_kick,
        fn64_runtime::TaskStartCounts {
            gfx: 0,
            audio: 0,
            other: 1
        },
        "an unclassifiable raw kick must stay visible"
    );
    assert_eq!(starts.gfx() + starts.audio(), 0);
    assert_eq!(crate::task_counts(), (0, 0));
}

#[test]
fn two_consecutive_normal_tasks_retire_running_lineage_without_yield_query() {
    crate::load_rom(Vec::new());
    let mut rdram = vec![0u8; 0x1000];
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
        let program = [0x0000_000du32];
        let bytes: Vec<u8> = program.into_iter().flat_map(u32::to_be_bytes).collect();
        host.device_fabric
            .rsp_memory_mut()
            .write_bytes(
                fn64_runtime::RspMemAddr::from_parts(fn64_runtime::RspMemoryBank::Imem, 0),
                &bytes,
            )
            .unwrap();
    });
    let mut ctx = ctx_zeroed();

    for task_offset in [0x40, 0x80] {
        crate::pi::set_live_sp_pc(0);
        let task_addr = RdramAddr::from_offset(task_offset);
        retain_loaded_rsp_task(PendingLoadedRspTask {
            task_addr,
            header: OsTaskHeader::default(),
            resumed_data_identity: None,
        });
        ctx.r4 = 0x8000_0000 + u64::from(task_offset);

        unsafe { osSpTaskStartGo_recomp(rdram.as_mut_ptr(), &mut ctx) };

        assert!(
            crate::host_evidence_snapshot().rsp_task_lineages.is_empty(),
            "normal task {task_offset:#x} must retire before another task starts"
        );
        let deadline = crate::next_device_deadline().expect("normal task completion deadline");
        crate::advance_virtual_time(deadline);
    }
}

pub(super) fn kick_poll_program(rdram: &mut [u8], program: &[u32]) {
    kick_with_status(rdram, program, 1);
}

fn kick_with_status(rdram: &mut [u8], program: &[u32], status: u32) {
    crate::load_rom(Vec::new());
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
        host.device_fabric
            .rsp_memory_mut()
            .write_bytes(
                fn64_runtime::RspMemAddr::from_parts(fn64_runtime::RspMemoryBank::Imem, 0),
                &program
                    .iter()
                    .copied()
                    .flat_map(u32::to_be_bytes)
                    .collect::<Vec<_>>(),
            )
            .unwrap();
    });
    crate::pi::set_live_sp_pc(0);
    assert!(crate::pi::write_live_device_mmio(
        0xFFFF_FFFF_A404_0010,
        status
    ));
}

#[test]
fn lle_poll_waits_for_cpu_signal_before_microcode_acknowledges() {
    let mut rdram = vec![0u8; 0x1000];
    // MFC0 SP_STATUS, mask SIG0, branch until set, then acknowledge with
    // SIG1 and BREAK. A retained phase must not manufacture either signal.
    kick_poll_program(
        &mut rdram,
        &[
            0x4002_2000,
            0x3042_0080,
            0x1040_fffd,
            0,
            0x2403_1000,
            0x4083_2000,
            0x0000_000d,
        ],
    );
    assert_eq!(
        crate::pi::live_sp_halt_wait(),
        fn64_runtime::SpHaltWait::RunningUnscheduled
    );
    crate::advance_virtual_time(crate::sim_time() + 1);
    assert_eq!(
        crate::pi::live_sp_status()
            & (fn64_runtime::SP_STATUS_YIELD | fn64_runtime::SP_STATUS_YIELDED),
        0
    );
    crate::pi::write_live_sp_status(fn64_runtime::SP_SET_YIELD);
    crate::advance_virtual_time(crate::sim_time() + 1_000_000);
    assert_ne!(
        crate::pi::live_sp_status() & fn64_runtime::SP_STATUS_YIELDED,
        0
    );
    assert_eq!(
        crate::pi::live_sp_halt_wait(),
        fn64_runtime::SpHaltWait::Halted
    );
}

#[test]
fn lle_poll_refetches_dma_input_after_the_guest_updates_rdram() {
    let mut rdram = vec![0u8; 0x1000];
    // Each iteration programs an eight-byte DMA to DMEM zero, then
    // reloads its first word. Only the CPU store can release the loop.
    kick_poll_program(
        &mut rdram,
        &[
            0x2403_0100,
            0x4080_0000,
            0x4083_0800,
            0x4080_1000,
            0x8c02_0000,
            0x1040_fffb,
            0,
            0xac02_0080,
            0x0000_000d,
        ],
    );
    assert_eq!(
        crate::pi::live_sp_halt_wait(),
        fn64_runtime::SpHaltWait::RunningUnscheduled
    );
    rdram[0x100..0x104].copy_from_slice(&0x1234_abcdu32.to_ne_bytes());
    for _ in 0..3 {
        crate::advance_virtual_time(crate::sim_time() + 1_000_000);
    }
    assert_eq!(
        crate::pi::live_sp_halt_wait(),
        fn64_runtime::SpHaltWait::Halted
    );
    with_host(|host| {
        assert_eq!(
            host.device_fabric
                .rsp_memory()
                .read_word(fn64_runtime::RspMemAddr::from_parts(
                    fn64_runtime::RspMemoryBank::Dmem,
                    0x80
                ))
                .unwrap(),
            0x1234_abcd
        );
    });
}

mod sig2_order {
    use super::{kick_poll_program, kick_with_status, with_executor, with_host};
    use fn64_audio::rsp::{rsp_cycles_to_master, run_imem, runtime::RspMachine, RspExitReason};
    use fn64_runtime::{InterruptSource, SpHaltWait, SP_STATUS_INTERRUPT_ON_BREAK as IOB};

    const SIG2: u32 = 1 << 9;
    const CLEAR: u32 = 1 << 13;
    const STATUS: u64 = 0xffff_ffff_a404_0010;
    const STOP: u32 = fn64_runtime::SP_STATUS_HALT | fn64_runtime::SP_STATUS_BROKE;
    const SET_INDEX: usize = 32;

    // Enable interrupt-on-break, then do independent scalar work around
    // MTC0 r3, SP_STATUS. Only the explicit write can set SIG2.
    fn program(set: bool) -> Vec<u32> {
        let mut words = vec![0x2404_0100, 0x4084_2000, 0x2403_4000, 0x2402_0000];
        words.resize(SET_INDEX, 0x2442_0001);
        words.push(if set { 0x4083_2000 } else { 0 });
        words.resize(41, 0x2442_0001);
        words.push(0x0000_000d);
        words
    }

    fn start(rdram: &mut [u8], words: &[u32]) {
        with_executor(|e| *e = fn64_runtime::Executor::new());
        crate::configure_kernel_authority(fn64_runtime::KernelAuthority::guest_kernel());
        kick_poll_program(rdram, words);
        crate::pi::set_mi_interrupt_mask(InterruptSource::Sp.bit());
    }

    fn sample() -> (u32, bool) {
        let pending = crate::device_snapshot().mi_pending & InterruptSource::Sp.bit() != 0;
        assert_eq!(crate::pi::cpu_interrupt_pending(), pending);
        (crate::pi::live_sp_status(), pending)
    }

    fn finish(deadline: u64) -> (u32, bool) {
        crate::advance_virtual_time(deadline - 1);
        assert!(!sample().1);
        crate::advance_virtual_time(deadline);
        let done = sample();
        assert_eq!(done.1, done.0 & IOB != 0);
        assert_eq!(done.0 & STOP, STOP);
        assert!(crate::pi::write_live_device_mmio(STATUS, 1 << 3));
        assert_eq!(sample(), (done.0, false));
        with_host(|h| *h = crate::HostState::default());
        with_executor(|e| *e = fn64_runtime::Executor::new());
        done
    }

    #[test]
    fn hw1_break_samples_intbreak_at_completion() {
        for enabled in [false, true] {
            let mut ram = [0; 4096];
            start(&mut ram, &[0x0000_000d]);
            if enabled {
                assert!(crate::pi::write_live_device_mmio(STATUS, 1 << 8));
            }
            crate::advance_virtual_time(crate::next_device_deadline().unwrap());
            assert_eq!(sample(), (STOP | if enabled { IOB } else { 0 }, enabled));
            with_host(|h| *h = crate::HostState::default());
            with_executor(|e| *e = fn64_runtime::Executor::new());
        }
    }

    fn uninterrupted(set: bool, split: usize) {
        // Reference ordering only. Stop after exactly 'split' instructions,
        // apply the real fabric command and resume from the returned PC.
        let words = program(set);
        let mut scratch = [0u8; 4096];
        let mut machine = RspMachine::new(&mut scratch);
        machine.set_sp_status_raw(0);
        let prefix = run_imem(&words, 0, &mut machine, split as u64);
        assert_eq!(prefix.reason, RspExitReason::StepLimit);
        assert_eq!(prefix.pc, 0x1000 + 4 * split as u32);
        assert_eq!(prefix.steps, split as u64);
        let mut fabric = crate::HostState::default().device_fabric;
        fabric.commit_rsp_execution_state(prefix.pc, machine.sp_status());
        let before = fabric.sp_status();
        assert_eq!(
            before,
            IOB | if set && split > SET_INDEX { SIG2 } else { 0 }
        );
        fabric.write_sp_status(CLEAR);
        assert_eq!(fabric.sp_status(), IOB);
        machine.set_sp_status_raw(fabric.sp_status());
        let suffix = run_imem(&words, prefix.pc, &mut machine, words.len() as u64);
        assert_eq!(suffix.reason, RspExitReason::Broke);
        assert_eq!(prefix.steps + suffix.steps, words.len() as u64);
        let expected = machine.sp_status();
        assert_eq!(
            expected,
            IOB | STOP | if set && split <= SET_INDEX { SIG2 } else { 0 }
        );

        // Raw dispatch has no instruction callback. Use the very same
        // interpreter's accumulated issue cycles, strictly inside the task.
        let mut rdram = [0u8; 4096];
        start(&mut rdram, &words);
        let now = crate::sim_time();
        let start_state = sample();
        let at = now + rsp_cycles_to_master(prefix.rsp_cycles);
        let deadline = now + rsp_cycles_to_master(prefix.rsp_cycles + suffix.rsp_cycles);
        let signal_at = now + rsp_cycles_to_master((SET_INDEX + 1) as u64);
        assert_eq!(deadline - now, 63);
        assert_eq!(
            crate::pi::live_sp_halt_wait(),
            SpHaltWait::CompletesAt(fn64_runtime::EmulatedInstant::new(deadline))
        );
        assert_eq!(start_state, (IOB, false));
        assert_eq!(
            crate::next_device_deadline(),
            Some(if set { signal_at } else { deadline })
        );
        if set && signal_at < at {
            crate::advance_virtual_time(signal_at);
            assert_eq!(sample(), (IOB | SIG2, false));
            assert_eq!(crate::next_device_deadline(), Some(deadline));
        }
        assert!(now < at && at < deadline - 1);
        crate::advance_virtual_time(at);
        let visible = sample();
        assert!(crate::pi::write_live_device_mmio(STATUS, CLEAR));
        let cleared = sample();
        if set && at < signal_at {
            crate::advance_virtual_time(signal_at - 1);
            assert_eq!(sample(), (IOB, false));
            crate::advance_virtual_time(signal_at);
            assert_eq!(sample(), (IOB | SIG2, false));
        }
        assert_eq!(crate::next_device_deadline(), Some(deadline));
        let done = finish(deadline);
        assert_eq!(
            (visible, cleared, done),
            ((before, false), (IOB, false), (expected, true))
        );
    }

    #[test]
    fn clear_before_late_write() {
        uninterrupted(true, 16);
    }

    #[test]
    fn clear_after_late_write() {
        uninterrupted(true, 37);
    }

    #[test]
    fn break_without_signal_write() {
        uninterrupted(false, 16);
    }

    fn retained(split: usize) {
        // Wait on SIG0. This is a real raw-dispatch suspension point.
        let mut words = program(true);
        words.splice(split..split, [0x4005_2000, 0x30a5_0080, 0x10a0_fffd, 0]);
        let mut rdram = [0u8; 4096];
        start(&mut rdram, &words);
        assert_eq!(
            crate::pi::live_sp_halt_wait(),
            SpHaltWait::RunningUnscheduled
        );
        assert_eq!(
            sample(),
            (IOB | if split > SET_INDEX { SIG2 } else { 0 }, false)
        );
        assert!(crate::pi::write_live_device_mmio(
            STATUS,
            CLEAR | fn64_runtime::SP_SET_YIELD
        ));
        let released = IOB | fn64_runtime::SP_STATUS_YIELD;
        assert_eq!(sample(), (released, false));
        crate::advance_virtual_time(crate::sim_time() + 1);
        let deadline = crate::next_device_deadline().expect("released poll reached BREAK");
        let done = finish(deadline);
        assert_eq!(
            done,
            (
                released | STOP | if split <= SET_INDEX { SIG2 } else { 0 },
                true
            )
        );
    }

    #[test]
    fn retained_clear_before_write() {
        retained(16);
    }

    #[test]
    fn retained_clear_after_write() {
        retained(37);
    }

    #[test]
    fn repeated_signal_commands_preserve_unrelated_cpu_bits() {
        let mut words = program(true);
        words[10..14].copy_from_slice(&[0x4083_2000, 0x4083_2000, 0x2405_2000, 0x4085_2000]);
        let mut rdram = [0u8; 4096];
        start(&mut rdram, &words);
        let now = crate::sim_time();
        let other = fn64_runtime::SP_STATUS_YIELD;
        // The third transfer incurs the pipeline's load/store spacing stall.
        // Time the prefixes independently of the queued signal events.
        let mut scratch = [0u8; 4096];
        let mut reference = RspMachine::new(&mut scratch);
        let mut pc = 0;
        let mut elapsed = 0;
        let mut retired = 0;
        for (n, cycles, bits) in [
            (11, 11, SIG2),
            (12, 12, other | SIG2),
            (14, 15, other),
            (33, 34, other | SIG2),
        ] {
            let prefix = run_imem(&words, pc, &mut reference, n - retired);
            assert_eq!(prefix.reason, RspExitReason::StepLimit);
            retired += prefix.steps;
            pc = prefix.pc;
            elapsed += prefix.rsp_cycles;
            assert_eq!(elapsed, cycles);
            let at = now + rsp_cycles_to_master(elapsed);
            assert_eq!(crate::next_device_deadline(), Some(at));
            crate::advance_virtual_time(at);
            assert_eq!(sample(), (IOB | bits, false));
            if n == 11 {
                assert!(crate::pi::write_live_device_mmio(
                    STATUS,
                    CLEAR | fn64_runtime::SP_SET_YIELD
                ));
                assert_eq!(sample(), (IOB | other, false));
            }
        }
        let tail = run_imem(&words, pc, &mut reference, 42);
        assert_eq!(tail.reason, RspExitReason::Broke);
        let deadline = now + rsp_cycles_to_master(elapsed + tail.rsp_cycles);
        assert_eq!(deadline - now, 65);
        assert_eq!(crate::next_device_deadline(), Some(deadline));
        assert_eq!(finish(deadline), (IOB | other | SIG2 | STOP, true));
    }

    #[test]
    fn equal_deadlines_obey_command_order_then_complete_without_leaking() {
        use fn64_runtime::{device::SpSignalWrite, Cycles, RcpTaskCompletionPlan::SpOnly};
        let mut f = crate::HostState::default().device_fabric;
        let t = Cycles::new(7);
        let set = 1 << 14;
        f.write_sp_status(1 << 8);
        f.start_rcp_task_with_signals(
            SpOnly,
            t,
            &[set, CLEAR, set].map(|command| SpSignalWrite { offset: t, command }),
        )
        .unwrap();
        let mut memory = fn64_runtime::rdram::Rdram::new(4096);
        f.advance_to(fn64_runtime::EmulatedInstant::new(6), &mut memory)
            .unwrap();
        assert_eq!(f.sp_status(), IOB);
        assert!(!f.interrupt_pending(InterruptSource::Sp));
        f.advance_to(fn64_runtime::EmulatedInstant::new(7), &mut memory)
            .unwrap();
        assert_eq!(f.sp_status(), IOB | SIG2 | STOP);
        assert!(f.interrupt_pending(InterruptSource::Sp));
        assert_eq!(f.next_deadline(), None);
        f.write_sp_status(CLEAR | (1 << 3));
        f.start_rcp_task_with_signals(SpOnly, t, &[]).unwrap();
        assert_eq!(f.sp_status(), IOB);
        assert!(!f.interrupt_pending(InterruptSource::Sp));
        f.advance_to(fn64_runtime::EmulatedInstant::new(14), &mut memory)
            .unwrap();
        assert_eq!(f.sp_status(), IOB | STOP);
        assert!(f.interrupt_pending(InterruptSource::Sp));
        assert_eq!(f.next_deadline(), None);
    }

    const STALLED_PAIR: [u32; 5] = [
        0x2403_4000,
        0x4a03_1054,
        0x4083_2000,
        0x4a05_0920,
        0x0000_000d,
    ];

    #[test]
    fn stalled_vector_partner_delays_sig2_past_cpu_clear() {
        // ADDIU + VADDC issue at 0. MTC0 pairs with VLT, which needs
        // VADDC's result at 4. The pair ends at RSP cycle 5, BREAK at 6.
        let mut rdram = [0; 4096];
        start(&mut rdram, &STALLED_PAIR);
        let deadline = crate::pi::live_sp_halt_wait();
        let first = crate::next_device_deadline();
        crate::advance_virtual_time(5);
        let before_clear = sample();
        assert!(crate::pi::write_live_device_mmio(STATUS, CLEAR));
        crate::advance_virtual_time(7);
        let before_set = sample();
        crate::advance_virtual_time(8);
        let after_set = sample();
        let done = finish(9);
        assert_eq!(
            deadline,
            SpHaltWait::CompletesAt(fn64_runtime::EmulatedInstant::new(9))
        );
        assert_eq!(
            (first, before_clear, before_set, after_set, done),
            (
                Some(8),
                (0, false),
                (0, false),
                (SIG2, false),
                (STOP | SIG2, false)
            )
        );
    }

    #[test]
    fn open_signal_survives_step_limit_until_pair_or_end() {
        for resume in [false, true] {
            let mut machine = RspMachine::new(&mut []);
            machine.capture_signal_writes();
            let prefix = run_imem(&STALLED_PAIR, 0, &mut machine, 3);
            assert_eq!(prefix.reason, RspExitReason::StepLimit);
            assert_eq!(prefix.rsp_cycles, 2);
            if resume {
                let tail = run_imem(&STALLED_PAIR, prefix.pc, &mut machine, 2);
                assert_eq!(tail.reason, RspExitReason::Broke);
                assert_eq!(prefix.rsp_cycles + tail.rsp_cycles, 6);
            }
            let writes = machine.take_signal_writes();
            assert_eq!(writes.len(), 1);
            assert_eq!(writes[0].command, 1 << 14);
            assert_eq!(writes[0].offset.get(), if resume { 8 } else { 3 });
            assert!(machine.take_signal_writes().is_empty());
        }
    }

    #[test]
    fn overlay_keeps_the_kick_time_origin() {
        // Set SIG2, then DMA eight bytes from RDRAM 0x200 to the next
        // two IMEM words at 0x1020. The replacement clears SIG2.
        let words = [
            0x2403_4000,
            0x4083_2000,
            0x2402_0200,
            0x4082_0800,
            0x2403_1020,
            0x4083_0000,
            0x2404_0007,
            0x4084_1000,
            0,
            0,
            0x0000_000d,
        ];
        let mut rdram = [0; 4096];
        rdram[0x200..0x204].copy_from_slice(&0x2403_2000u32.to_ne_bytes());
        rdram[0x204..0x208].copy_from_slice(&0x4083_2000u32.to_ne_bytes());
        start(&mut rdram, &words);
        // Transfer spacing puts the writes at RSP ends 2 and 14.
        assert_eq!(crate::next_device_deadline(), Some(3));
        crate::advance_virtual_time(3);
        assert_eq!(sample(), (SIG2, false));
        assert_eq!(crate::next_device_deadline(), Some(21));
        crate::advance_virtual_time(21);
        assert_eq!(sample(), (0, false));
        assert_eq!(finish(23), (STOP, false));
    }

    #[test]
    fn taken_delay_signal_precedes_branch_bubble() {
        let mut words = program(false);
        words[SET_INDEX - 1] = 0x1000_0002; // branch over one instruction
        words[SET_INDEX] = 0x4083_2000;
        let mut rdram = [0; 4096];
        start(&mut rdram, &words);
        let now = crate::sim_time();
        let at = now + rsp_cycles_to_master((SET_INDEX + 1) as u64);
        assert_eq!(crate::next_device_deadline(), Some(at));
        crate::advance_virtual_time(at);
        assert_eq!(sample(), (IOB | SIG2, false));
        assert_eq!(finish(now + 63), (IOB | SIG2 | STOP, true));
    }

    #[test]
    fn rejected_schedule_leaves_no_partial_task() {
        use fn64_runtime::{device::SpSignalWrite, Cycles, DeviceFault, RcpTaskCompletionPlan};
        let mut fabric = crate::HostState::default().device_fabric;
        let before = fabric.evidence_snapshot();
        let write = |at, command| SpSignalWrite {
            offset: Cycles::new(at),
            command,
        };
        for invalid in [
            write(0, CLEAR),
            write(1, CLEAR),
            write(8, CLEAR),
            write(2, 0),
            write(3, CLEAR | 1),
        ] {
            assert_eq!(
                fabric.start_rcp_task_with_signals(
                    RcpTaskCompletionPlan::SpOnly,
                    Cycles::new(7),
                    &[write(2, CLEAR), invalid],
                ),
                Err(DeviceFault::InvalidSpSignalWrite { index: 1 })
            );
            assert_eq!(fabric.evidence_snapshot(), before);
        }
        assert_eq!(
            fabric.start_rcp_task_with_signals(
                RcpTaskCompletionPlan::SpThenDpFullSync,
                Cycles::new(u64::MAX),
                &[write(2, CLEAR)],
            ),
            Err(DeviceFault::DeadlineOverflow)
        );
        assert_eq!(fabric.evidence_snapshot(), before);
    }

    #[test]
    fn reload_cancels_unpublished_writes_and_completion() {
        let mut rdram = [0; 4096];
        start(&mut rdram, &program(true));
        assert_eq!(crate::next_device_deadline(), Some(50));
        crate::load_rom(Vec::new());
        with_host(|host| {
            let state = host.device_fabric.evidence_snapshot();
            assert!(state.pending_sp_token.is_none());
            assert!(state.scheduled_events.is_empty());
        });
        crate::advance_virtual_time(64);
        assert_eq!(sample().0 & SIG2, 0);
        assert!(!sample().1);
        with_host(|h| *h = crate::HostState::default());
        with_executor(|e| *e = fn64_runtime::Executor::new());
    }

    #[test]
    fn raw_sp_set_halt_before_completion_allows_restart_and_cancels_polling_task() {
        let mut rdram = [0u8; 4096];
        start(&mut rdram, &program(true));
        let first_deadline = crate::next_device_deadline().expect("first kick scheduled");
        // CPU force-halts the RSP before the deferred SP completion fires.
        assert!(crate::pi::write_live_device_mmio(STATUS, 1 << 1));
        assert_eq!(crate::pi::live_sp_halt_wait(), SpHaltWait::Halted);
        assert_eq!(crate::next_device_deadline(), None);

        // Reload PC and clear HALT immediately -- must not panic with SpBusy.
        crate::pi::set_live_sp_pc(0);
        assert!(crate::pi::write_live_device_mmio(STATUS, 1 << 0));
        let SpHaltWait::CompletesAt(second_deadline) = crate::pi::live_sp_halt_wait() else {
            panic!("second kick must schedule SP completion");
        };
        assert!(second_deadline.get() >= first_deadline);
        let done = finish(second_deadline.get());
        assert_eq!(done, (IOB | SIG2 | STOP, true));

        // Now start a polling RSP task that loops on SIG0, then verify
        // conflicting CLR_HALT | SET_HALT is a no-op before force-halting it.
        let poll_loop = [0x4005_2000u32, 0x30a5_0080, 0x10a0_fffd, 0, 0x0000_000d];
        start(&mut rdram, &poll_loop);
        assert!(crate::task_dispatch::lle_poll_pending());
        assert!(crate::pi::write_live_device_mmio(
            STATUS,
            fn64_runtime::device::SP_CLR_HALT | fn64_runtime::device::SP_SET_HALT,
        ));
        assert!(
            crate::task_dispatch::lle_poll_pending(),
            "conflicting CLR_HALT | SET_HALT must not cancel an active polling task"
        );
        assert!(crate::pi::write_live_device_mmio(
            STATUS,
            fn64_runtime::device::SP_SET_HALT,
        ));
        assert!(!crate::task_dispatch::lle_poll_pending());
        assert_eq!(crate::pi::live_sp_halt_wait(), SpHaltWait::Halted);

        // Restart directly on the same live fabric (no ROM reload / host reset):
        // overwrite IMEM[0] with BREAK, reset SP_PC = 0, and clear HALT.
        assert!(crate::pi::write_live_device_mmio(0xA400_1000, 0x0000_000d));
        crate::pi::set_live_sp_pc(0);
        assert!(crate::pi::write_live_device_mmio(
            STATUS,
            fn64_runtime::device::SP_CLR_HALT,
        ));
        let done_after = crate::next_device_deadline().expect("post-halt kick scheduled");
        assert_eq!(finish(done_after), (STOP, false));
        with_host(|h| *h = crate::HostState::default());
        with_executor(|e| *e = fn64_runtime::Executor::new());
    }

    #[test]
    fn polling_rsp_mtc0_set_intr_wakes_cpu_to_clear_signal_and_resume() {
        // Mirrors persistent RSP handshake:
        //   lui  r1, 0x0001
        //   ori  r1, r1, 0x0010     ; SP_SET_SIG3 | SP_SET_INTR
        //   mtc0 r1, c4             ; raise SIG3 and MI_INTR.SP
        //   ori  r28, r0, 0x0400
        // loop:
        //   andi r28, r28, 0x0400
        //   bne  r28, r0, loop
        //   mfc0 r28, c4            ; delay slot reads SP_STATUS
        //   ori  r2, r0, 0x005a
        //   sw   r2, 0x0010(r0)     ; prove post-wake execution ran
        //   break
        const SIG3: u32 = 1 << 10;
        const CLR_SIG3: u32 = 1 << 15;
        let words = [
            0x3c01_0001u32,
            0x3421_0010,
            0x4081_2000,
            0x341c_0400,
            0x339c_0400,
            0x1780_fffe,
            0x401c_2000,
            0x3402_005a,
            0xac02_0010,
            0x0000_000d,
        ];
        let mut rdram = [0u8; 4096];
        start(&mut rdram, &words);

        // Suspended in polling state with SIG3 set AND MI_INTR.SP raised!
        assert!(crate::task_dispatch::lle_poll_pending());
        assert_eq!(sample(), (SIG3, true));

        // CPU SP ISR acknowledges SP interrupt and clears SIG3.
        assert!(crate::pi::write_live_device_mmio(
            STATUS,
            fn64_runtime::device::SP_CLR_INTR | CLR_SIG3,
        ));
        assert_eq!(sample(), (0, false));

        // Next device boundary wakes the polling RSP to write DMEM[0x10] and BREAK.
        crate::advance_virtual_time(crate::sim_time() + 1);
        assert!(!crate::task_dispatch::lle_poll_pending());
        let marker = with_host(|host| {
            let dmem = host
                .device_fabric
                .rsp_memory()
                .bank(fn64_runtime::RspMemoryBank::Dmem);
            u32::from_be_bytes(dmem[0x10..0x14].try_into().unwrap())
        });
        assert_eq!(marker, 0x005a);
        let deadline = crate::next_device_deadline().expect("resumed task reached BREAK");
        assert_eq!(finish(deadline), (STOP, false));
    }

    #[test]
    fn uninterrupted_raw_kick_mtc0_set_intr_fires_before_break() {
        let mut words = [0u32; 16];
        // ori r3, r0, 0x0010 (SP_SET_INTR); mtc0 r3, c4; nops; break
        words[0] = 0x3403_0010;
        words[1] = 0x4083_2000;
        words[15] = 0x0000_000d;
        let mut rdram = [0u8; 4096];
        start(&mut rdram, &words);
        let now = crate::sim_time();
        let intr_at = crate::next_device_deadline().expect("SP_SET_INTR event scheduled");
        let SpHaltWait::CompletesAt(break_at) = crate::pi::live_sp_halt_wait() else {
            panic!("expected scheduled BREAK completion");
        };
        assert!(now < intr_at && intr_at < break_at.get());

        // Before the MTC0 deadline, MI_INTR.SP is still clear.
        crate::advance_virtual_time(intr_at - 1);
        assert_eq!(sample(), (0, false));

        // At the MTC0 deadline, MI_INTR.SP fires while RSP is still running.
        crate::advance_virtual_time(intr_at);
        assert_eq!(sample(), (0, true));
        assert!(crate::pi::write_live_device_mmio(
            STATUS,
            fn64_runtime::device::SP_CLR_INTR,
        ));
        assert_eq!(sample(), (0, false));

        // BREAK leaves MI_INTR.SP clear because INTBREAK is off.
        assert_eq!(finish(break_at.get()), (STOP, false));
        with_host(|h| *h = crate::HostState::default());
        with_executor(|e| *e = fn64_runtime::Executor::new());
    }

    fn marker() -> u32 {
        with_host(|host| {
            let dmem = host
                .device_fabric
                .rsp_memory()
                .bank(fn64_runtime::RspMemoryBank::Dmem);
            u32::from_be_bytes(dmem[0x10..0x14].try_into().unwrap())
        })
    }

    /// The RSP stopped at `halt_at` by its own MTC0: HALT alone, no interrupt,
    /// nothing after the MTC0 ran, and clearing HALT continues from there.
    fn halted_itself_then_continues(running: u32, halt_at: u64, pc: u32) {
        crate::advance_virtual_time(halt_at - 1);
        assert_ne!(crate::pi::live_sp_halt_wait(), SpHaltWait::Halted);
        assert!(!sample().1);
        crate::advance_virtual_time(halt_at);
        assert_eq!(crate::pi::live_sp_halt_wait(), SpHaltWait::Halted);
        assert_eq!(sample(), (running | fn64_runtime::SP_STATUS_HALT, false));
        assert_eq!(marker(), 0);
        assert_eq!(with_host(|host| host.device_fabric.sp_pc()), pc);
        crate::advance_virtual_time(halt_at + 1_000);
        assert_eq!(sample(), (running | fn64_runtime::SP_STATUS_HALT, false));

        assert!(crate::pi::write_live_device_mmio(
            STATUS,
            fn64_runtime::device::SP_CLR_HALT
        ));
        let break_at = crate::next_device_deadline().expect("the rest reaches BREAK");
        assert_eq!(finish(break_at), (running | STOP, running & IOB != 0));
    }

    #[test]
    fn hw2b_sstep_halts_after_one_instruction() {
        let mut ram = [0u8; 4096];
        with_executor(|e| *e = fn64_runtime::Executor::new());
        crate::configure_kernel_authority(fn64_runtime::KernelAuthority::guest_kernel());
        kick_with_status(
            &mut ram,
            &[
                0x2401_0001,
                0x2421_0001,
                0x1000_0002,
                0xac01_0010,
                0xac00_0010,
                13,
            ],
            0x41,
        );
        for pc in [4, 8, 12, 20] {
            let deadline = crate::next_device_deadline().unwrap();
            crate::advance_virtual_time(deadline);
            assert_eq!(
                sample(),
                (
                    fn64_runtime::SP_STATUS_HALT | fn64_runtime::SP_STATUS_SINGLE_STEP,
                    false
                )
            );
            assert_eq!(with_host(|h| h.device_fabric.sp_pc()), pc);
            assert_eq!(marker(), if pc == 20 { 2 } else { 0 });
            assert!(crate::pi::write_live_device_mmio(STATUS, 1));
        }
        let deadline = crate::next_device_deadline().unwrap();
        crate::advance_virtual_time(deadline);
        assert_eq!(
            sample(),
            (STOP | fn64_runtime::SP_STATUS_SINGLE_STEP, false)
        );
    }

    #[test]
    fn raw_kick_that_halts_itself_leaves_broke_and_the_interrupt_alone() {
        // ori r1, r0, SP_SET_HALT; mtc0 r1, c4; nops; sw r1, 0x10(r0); break
        let words = [0x3401_0002, 0x4081_2000, 0, 0, 0xac01_0010, 0x0000_000d];
        let mut rdram = [0u8; 4096];
        start(&mut rdram, &words);
        assert_eq!(sample(), (0, false));
        let SpHaltWait::CompletesAt(halt_at) = crate::pi::live_sp_halt_wait() else {
            panic!(
                "the halt is scheduled: {:?}",
                crate::pi::live_sp_halt_wait()
            );
        };
        halted_itself_then_continues(0, halt_at.get(), 8);
    }

    #[test]
    fn polling_rsp_that_halts_itself_after_a_resume_leaves_broke_alone() {
        // Wait for SIG0, then halt and set SIG2 with one command.
        let words = [
            0x4005_2000,
            0x30a5_0080,
            0x10a0_fffd,
            0,
            0x3401_4002,
            0x4081_2000,
            0,
            0xac01_0010,
            0x0000_000d,
        ];
        let mut rdram = [0u8; 4096];
        start(&mut rdram, &words);
        assert!(crate::task_dispatch::lle_poll_pending());
        assert!(crate::pi::write_live_device_mmio(
            STATUS,
            fn64_runtime::SP_SET_YIELD
        ));
        crate::advance_virtual_time(crate::sim_time() + 1);
        assert!(!crate::task_dispatch::lle_poll_pending());
        let SpHaltWait::CompletesAt(halt_at) = crate::pi::live_sp_halt_wait() else {
            panic!(
                "the halt is scheduled: {:?}",
                crate::pi::live_sp_halt_wait()
            );
        };
        halted_itself_then_continues(fn64_runtime::SP_STATUS_YIELD | SIG2, halt_at.get(), 0x18);
    }
}

#[test]
fn raw_rsp_queue_tests_live_signals_before_break() {
    const STATUS: u64 = 0xffff_ffff_a404_0010;
    const KICK: u32 = (1 << 14) | 5;
    let mut rdram = [0; 4096];
    for notify in [false, true] {
        with_executor(|e| *e = fn64_runtime::Executor::new());
        // Consume SIG2, count a unit of work, and sample SIG2 again before BREAK.
        let program = [
            0x2402_2000,
            0x4082_2000,
            0x2463_0001,
            0xac03_0000,
            0x2404_0040,
            0x2484_ffff,
            0x1480_fffe,
            0,
            0x4005_2000,
            0x30a5_0200,
            0x14a0_fff5,
            0,
            0x0000_000d,
        ];
        kick_with_status(&mut rdram, &program, KICK);
        crate::advance_virtual_time(100);
        if notify {
            assert!(crate::pi::write_live_device_mmio(STATUS, KICK));
            assert!(crate::pi::write_live_device_mmio(STATUS, KICK));
        }
        crate::advance_virtual_time(3000);
        assert_eq!(
            crate::pi::live_sp_halt_wait(),
            fn64_runtime::SpHaltWait::Halted
        );
        with_host(|host| {
            let fabric = &host.device_fabric;
            assert_eq!(
                fabric
                    .rsp_memory()
                    .read_word(fn64_runtime::RspMemAddr::from_register(0))
                    .unwrap(),
                if notify { 2 } else { 1 }
            );
            assert_eq!(fabric.sp_status() & (0x200 | 3), 3);
            assert_eq!(fabric.sp_pc(), 52);
        });
    }
}

fn s1374_dmem_word(offset: u16) -> u32 {
    with_host(|host| {
        host.device_fabric
            .rsp_memory()
            .read_word(fn64_runtime::RspMemAddr::from_parts(
                fn64_runtime::RspMemoryBank::Dmem,
                offset,
            ))
            .unwrap()
    })
}

fn s1374_run_until_halted() {
    for _ in 0..2000 {
        if crate::pi::live_sp_halt_wait() == fn64_runtime::SpHaltWait::Halted {
            return;
        }
        crate::advance_virtual_time(crate::sim_time() + 50);
    }
    panic!(
        "RSP never halted; halt_wait={:?}",
        crate::pi::live_sp_halt_wait()
    );
}

/// Lock-free CPU/RSP signal-clear handshake (e.g., highpri request clear in a
/// branch delay slot followed by an RDRAM epilog reload). Suspending right
/// after the RSP's `MTC0 SP_STATUS` ensures a CPU epilog overwrite + signal
/// set before the clear is observed by the later RDRAM DMA, while one after
/// the clear survives in `SP_STATUS` and is observed at the conditional exit.
#[test]
fn s1374_signal_clear_checkpoint_preserves_cpu_epilog_and_request_handshake() {
    const STATUS: u64 = 0xffff_ffff_a404_0010;
    const SET_SIG3: u32 = 1 << 16;
    const SET_SIG4: u32 = 1 << 18;
    // [0..3] delay loop; [4..6] j [7] + delay-slot mtc0 (CLR_SIG4 | SET_SIG3);
    // [7..10] delay loop; [11..16] DMAIn RDRAM 0x200 -> DMEM 0x00 and load;
    // [17..18] if nonzero -> [27] (marker 1);
    // [19..20] mtc0 CLR_SIG3;
    // [21..25] mfc0 SP_STATUS, test SIG4 (0x0800), if set -> [30] (marker 2), else BREAK.
    const PROGRAM: [u32; 33] = [
        0x2401_0040, //  0: addiu r1, zero, 64
        0x2421_ffff, //  1: addiu r1, r1, -1
        0x1420_fffe, //  2: bne r1, zero, -2 (-> 1)
        0x0000_0000, //  3: nop
        0x3c04_0003, //  4: lui r4, 0x0003 (CLR_SIG4 | SET_SIG3)
        0x0800_0407, //  5: j 0x101c (word 7)
        0x4084_2000, //  6: mtc0 r4, SP_STATUS (delay slot)
        0x2401_0040, //  7: addiu r1, zero, 64
        0x2421_ffff, //  8: addiu r1, r1, -1
        0x1420_fffe, //  9: bne r1, zero, -2 (-> 8)
        0x0000_0000, // 10: nop
        0x2402_0200, // 11: addiu r2, zero, 0x0200
        0x4080_0000, // 12: mtc0 zero, SP_MEM_ADDR
        0x4082_0800, // 13: mtc0 r2, SP_DRAM_ADDR
        0x2403_0007, // 14: addiu r3, zero, 7 (8 bytes)
        0x4083_1000, // 15: mtc0 r3, SP_RD_LEN
        0x8c06_0000, // 16: lw r6, 0(zero)
        0x14c0_0009, // 17: bne r6, zero, +9 (-> 27)
        0x0000_0000, // 18: nop
        0x3405_8000, // 19: ori r5, zero, 0x8000 (CLR_SIG3)
        0x4085_2000, // 20: mtc0 r5, SP_STATUS
        0x4008_2000, // 21: mfc0 r8, SP_STATUS
        0x3108_0800, // 22: andi r8, r8, 0x0800 (SIG4)
        0x1500_0006, // 23: bne r8, zero, +6 (-> 30)
        0x0000_0000, // 24: nop
        0x0000_000d, // 25: break (orphaned work -> marker stays 0)
        0x0000_0000, // 26: nop
        0x2407_0001, // 27: addiu r7, zero, 1 (seen via RDRAM epilog)
        0xac07_0010, // 28: sw r7, 0x10(zero)
        0x0000_000d, // 29: break
        0x2407_0002, // 30: addiu r7, zero, 2 (seen via SIG4)
        0xac07_0010, // 31: sw r7, 0x10(zero)
        0x0000_000d, // 32: break
    ];

    let run_case = |label: &str| {
        for cpu_at in [10u64, 50, 150, 220, 350, 500, 700] {
            let mut rdram = vec![0u8; 0x1000];
            with_executor(|executor| *executor = fn64_runtime::Executor::new());
            kick_with_status(&mut rdram, &PROGRAM, SET_SIG3 | SET_SIG4 | 5);
            assert!(
                lle_poll_pending(),
                "{label} cpu_at={cpu_at}: must suspend at MTC0 SP_STATUS"
            );
            crate::advance_virtual_time(cpu_at);
            rdram[0x200..0x204].copy_from_slice(&1u32.to_ne_bytes());
            assert!(crate::pi::write_live_device_mmio(STATUS, SET_SIG4));
            s1374_run_until_halted();
            let marker = s1374_dmem_word(0x10);
            assert!(
                marker == 1 || marker == 2,
                "{label} cpu_at={cpu_at}: CPU work was orphaned (marker={marker})"
            );
            if cpu_at <= 150 {
                assert_eq!(
                    marker, 1,
                    "{label} cpu_at={cpu_at}: RDRAM write before CLR_SIG4 must be seen by DMAIn"
                );
            }
        }
    };

    run_case("block");
    #[cfg(feature = "recomp-rs")]
    {
        fn64_cpu_runtime::cpi::set_issue_timing(Some(
            fn64_cpu_runtime::cpi::TransferPolicy::Carry,
        ));
        run_case("issue");
        fn64_cpu_runtime::cpi::set_issue_timing(None);
    }
}

/// Standalone (non-delay-slot) `MTC0 SP_STATUS` clearing a wake signal before
/// `DMAIn` (as in `RSPQCmd_WaitNewInput`) must also suspend so an intervening
/// CPU write + re-signal is never lost.
#[test]
fn s1374_standalone_signal_clear_checkpoint_observes_intervening_rdram_write() {
    const STATUS: u64 = 0xffff_ffff_a404_0010;
    const SET_SIG7: u32 = 1 << 24;
    const PROGRAM: [u32; 18] = [
        0x4008_2000, //  0: mfc0 r8, SP_STATUS
        0x3108_4000, //  1: andi r8, r8, 0x4000 (SIG7)
        0x1500_0002, //  2: bne r8, zero, +2 (-> 5)
        0x3c04_0080, //  3: lui r4, 0x0080 (CLR_SIG7 = 0x0080_0000)
        0x0000_000d, //  4: break
        0x4084_2000, //  5: mtc0 r4, SP_STATUS (standalone)
        0x2402_0200, //  6: addiu r2, zero, 0x0200
        0x4080_0000, //  7: mtc0 zero, SP_MEM_ADDR
        0x4082_0800, //  8: mtc0 r2, SP_DRAM_ADDR
        0x2403_0007, //  9: addiu r3, zero, 7 (8 bytes)
        0x4083_1000, // 10: mtc0 r3, SP_RD_LEN
        0x8c06_0000, // 11: lw r6, 0(zero)
        0x14c0_0003, // 12: bne r6, zero, +3 (-> 16)
        0x0000_0000, // 13: nop
        0x0800_0400, // 14: j 0x1000 (word 0)
        0x0000_0000, // 15: nop
        0xac06_0010, // 16: sw r6, 0x10(zero)
        0x0000_000d, // 17: break
    ];

    let run_case = |label: &str| {
        let mut rdram = vec![0u8; 0x1000];
        with_executor(|executor| *executor = fn64_runtime::Executor::new());
        kick_with_status(&mut rdram, &PROGRAM, SET_SIG7 | 5);
        assert!(lle_poll_pending(), "{label}: must suspend after CLR_SIG7");
        crate::advance_virtual_time(4);
        rdram[0x200..0x204].copy_from_slice(&0x1234_5678u32.to_ne_bytes());
        assert!(crate::pi::write_live_device_mmio(STATUS, SET_SIG7));
        s1374_run_until_halted();
        assert_eq!(s1374_dmem_word(0x10), 0x1234_5678, "{label}");
    };

    run_case("block");
    #[cfg(feature = "recomp-rs")]
    {
        fn64_cpu_runtime::cpi::set_issue_timing(Some(
            fn64_cpu_runtime::cpi::TransferPolicy::Carry,
        ));
        run_case("issue");
        fn64_cpu_runtime::cpi::set_issue_timing(None);
    }
}

/// A persistent paced RSP task (such as a continuous command queue) may run
/// indefinitely across resumed slices without hitting BREAK, so cumulative
/// steps across slices must not trip the single-slice admission bound.
#[test]
fn s1374_resumed_paced_rsp_continues_past_single_slice_step_bound() {
    const SET_SIG7: u32 = 1 << 24;
    const PROGRAM: [u32; 8] = [
        0x4008_2000, // 0: mfc0 r8, SP_STATUS
        0x3108_4000, // 1: andi r8, r8, 0x4000 (SIG7)
        0x1500_0002, // 2: bne r8, zero, +2 (-> 5)
        0x3c04_0080, // 3: lui r4, 0x0080 (CLR_SIG7)
        0x0000_000d, // 4: break
        0x4084_2000, // 5: mtc0 r4, SP_STATUS
        0xac04_0010, // 6: sw r4, 0x10(zero)
        0x0000_000d, // 7: break
    ];

    let mut rdram = vec![0u8; 0x1000];
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    kick_with_status(&mut rdram, &PROGRAM, SET_SIG7 | 5);
    assert!(lle_poll_pending());
    set_lle_poll_steps(1 << 26);
    s1374_run_until_halted();
    assert!(!lle_poll_pending());
    assert_eq!(s1374_dmem_word(0x10), 0x0080_0000);
}
