use super::*;
use crate::pi::{load_rom, set_save};
use crate::test_support::*;

fn install_eeprom(kind: fn64_runtime::SaveType) {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    load_rom(vec![0; 0x100]);
    set_save(Box::new(fn64_runtime::InMemorySaveStorage::for_device(
        kind,
    )));
}

fn write_logical_bytes(rdram: &mut [u8], offset: u32, bytes: &[u8]) {
    let mut view = fn64_runtime::RdramViewMut::from_storage(rdram);
    for (index, byte) in bytes.iter().copied().enumerate() {
        view.write_u8(
            RdramAddr::from_offset(offset + u32::try_from(index).unwrap()),
            byte,
        );
    }
}

fn read_logical_bytes(rdram: &[u8], offset: u32, len: usize) -> Vec<u8> {
    let view = fn64_runtime::RdramView::from_storage(rdram);
    (0..len)
        .map(|index| {
            view.read_u8(RdramAddr::from_offset(
                offset + u32::try_from(index).unwrap(),
            ))
        })
        .collect()
}

/// Write the Joybus frame at RDRAM 0 with command bit 0x01 set, as libultra
/// does for every frame it wants run, then read it back, which runs it.
fn raw_si_round_trip(rdram: &mut [u8]) {
    write_logical_bytes(rdram, 63, &[0x01]);
    let mut ctx = ctx_zeroed();
    ctx.r4 = 1;
    ctx.r5 = 0x8000_0000;
    unsafe { __osSiRawStartDma_recomp(rdram.as_mut_ptr(), &mut ctx) };
    assert_eq!(ctx.r2, 0);
    crate::advance_virtual_time(crate::next_device_deadline().unwrap());
    raw_si_read(rdram);
}

/// Read PIF RAM into RDRAM 0, which runs the frame the PIF already holds.
fn raw_si_read(rdram: &mut [u8]) {
    let mut ctx = ctx_zeroed();
    ctx.r4 = 0;
    ctx.r5 = 0x8000_0000;
    unsafe { __osSiRawStartDma_recomp(rdram.as_mut_ptr(), &mut ctx) };
    assert_eq!(ctx.r2, 0);
    crate::advance_virtual_time(crate::next_device_deadline().unwrap());
}

fn reset_controller_manager() {
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    with_host(|host| *host = HostState::default());
}

#[test]
fn os_si_device_busy_tracks_the_live_timed_si_channel() {
    reset_controller_manager();
    let mut rdram = vec![0u8; 64];
    let mut busy = ctx_zeroed();

    unsafe { __osSiDeviceBusy_recomp(std::ptr::null_mut(), &mut busy) };
    assert_eq!(busy.r2, 0);

    let mut dma = ctx_zeroed();
    dma.r4 = 0;
    dma.r5 = 0x8000_0000;
    unsafe { __osSiRawStartDma_recomp(rdram.as_mut_ptr(), &mut dma) };
    assert_eq!(dma.r2, 0);

    unsafe { __osSiDeviceBusy_recomp(std::ptr::null_mut(), &mut busy) };
    assert_eq!(busy.r2, 1);

    let deadline = crate::next_device_deadline().unwrap();
    crate::advance_virtual_time(deadline - 1);
    unsafe { __osSiDeviceBusy_recomp(std::ptr::null_mut(), &mut busy) };
    assert_eq!(busy.r2, 1);

    crate::advance_virtual_time(deadline);
    unsafe { __osSiDeviceBusy_recomp(std::ptr::null_mut(), &mut busy) };
    assert_eq!(busy.r2, 0);
}

fn initialize_controller_manager_for_test(channels: u8) {
    with_host(|host| {
        if !host.controller_manager.initialized {
            assert!(host.controller_manager.initialize());
        }
        host.controller_manager.set_channels(channels);
    });
}

fn complete_controller_poll(kind: ControllerPollKind, channels: u8) {
    initialize_controller_manager_for_test(channels);
    let queue = RdramAddr::from_offset(8);
    with_executor(|exec| {
        if exec.queue_activity(queue).is_none() {
            exec.create_mesg_queue(queue, 1);
        }
        exec.set_event_mesg(OS_EVENT_SI, queue, 0xCAFE);
    });
    start_controller_poll(queue, kind, usize::from(channels)).unwrap();
    crate::advance_virtual_time(crate::next_device_deadline().unwrap());
    assert_eq!(
        with_executor(|exec| exec.recv_mesg(999, queue, false)),
        fn64_runtime::RecvMesgOutcome::Delivered(0xCAFE)
    );
}

fn run_controller_init(
    rdram: &mut [u8],
    queue_vram: u64,
    bitpattern_vram: u64,
    status_vram: u64,
    thread: ThreadId,
) -> u64 {
    let queue = RdramAddr::from_gpr(queue_vram);
    with_executor(|exec| {
        exec.create_mesg_queue(queue, 1);
        exec.set_event_mesg(OS_EVENT_SI, queue, 0xCAFE);
    });
    unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
    let result = std::rc::Rc::new(std::cell::Cell::new(None));
    let thread_result = result.clone();
    let rdram_addr = rdram.as_mut_ptr() as usize;
    spawn_test_thread(thread, 10, move || {
        let mut init = ctx_zeroed();
        init.r4 = queue_vram;
        init.r5 = bitpattern_vram;
        init.r6 = status_vram;
        unsafe { osContInit_recomp(rdram_addr as *mut u8, &mut init) };
        thread_result.set(Some(init.r2));
    });
    assert!(crate::run_one_step());
    if result.get().is_none() {
        if let Some(deadline) = crate::next_device_deadline() {
            crate::advance_virtual_time(deadline);
        }
        crate::run_to_idle();
    }
    result
        .get()
        .expect("osContInit test coroutine did not resume after SI completion")
}

#[test]
fn os_cont_set_ch_limits_high_level_buffers_but_not_raw_channel_addressing() {
    reset_controller_manager();
    load_rom(vec![0; 0x100]);
    set_controller_port_state(1, fn64_runtime::PortState::StandardControllerNoPak);
    set_controller_state(1, 0x9000, -12, 34);

    let mut rdram = vec![0xA5; 0x200];
    initialize_controller_manager_for_test(4);

    let mut set_ch = ctx_zeroed();
    set_ch.r4 = 1;
    unsafe { osContSetCh_recomp(rdram.as_mut_ptr(), &mut set_ch) };
    assert_eq!(set_ch.r2, 0);

    rdram[0x40..0x50].fill(0xA5);
    complete_controller_poll(ControllerPollKind::Query, 1);
    let mut query = ctx_zeroed();
    query.r4 = 0x8000_0040;
    unsafe { osContGetQuery_recomp(rdram.as_mut_ptr(), &mut query) };
    assert!(rdram[0x40..0x44].iter().any(|&byte| byte != 0xA5));
    assert_eq!(&rdram[0x44..0x50], &[0xA5; 12]);

    rdram[0x60..0x78].fill(0xA5);
    complete_controller_poll(ControllerPollKind::Read, 1);
    let mut read = ctx_zeroed();
    read.r4 = 0x8000_0060;
    unsafe { osContGetReadData_recomp(rdram.as_mut_ptr(), &mut read) };
    let view = fn64_runtime::RdramView::from_storage(&rdram);
    assert!((0..6).any(|offset| { view.read_u8(RdramAddr::from_offset(0x60 + offset)) != 0xA5 }));
    assert!((6..24).all(|offset| { view.read_u8(RdramAddr::from_offset(0x60 + offset)) == 0xA5 }));

    // A leading zero advances an explicit Joybus packet to port 1. The
    // high-level manager's one-channel prefix must not hide that physical
    // port from raw PIF authority.
    let mut packet = [0u8; 64];
    packet[0] = 0;
    packet[1] = 1;
    packet[2] = 4;
    packet[3] = 0x01;
    packet[8] = 0xFE;
    crate::pi::with_pi_dma("raw port-1 read after osContSetCh(1)", |pi_dma| {
        execute_controller_pif(Cycles::ZERO, &mut packet, pi_dma)
    });
    assert_eq!(&packet[4..8], &[0x90, 0x00, 0xF4, 0x22]);

    assert_eq!(
        crate::host_evidence_snapshot().controller_manager,
        ControllerManagerEvidenceSnapshot {
            initialized: true,
            channels: 1,
        }
    );
}

#[test]
fn controller_manager_enforces_initialization_and_one_time_init() {
    reset_controller_manager();
    let mut rdram = vec![0xA5; 0x100].leak();

    let mut set_before_init = ctx_zeroed();
    set_before_init.r4 = 1;
    unsafe { osContSetCh_recomp(rdram.as_mut_ptr(), &mut set_before_init) };
    assert_eq!(
        with_host(|host| host.controller_manager.evidence_snapshot()),
        ControllerManagerEvidenceSnapshot {
            initialized: false,
            channels: 4,
        }
    );

    assert_eq!(
        run_controller_init(&mut rdram, 0x8000_0008, 0x8000_0010, 0x8000_0020, 350,),
        0
    );

    let mut set_after_init = ctx_zeroed();
    set_after_init.r4 = 1;
    unsafe { osContSetCh_recomp(rdram.as_mut_ptr(), &mut set_after_init) };

    rdram[0x40..0x60].fill(0x6B);
    let mut repeated_init = ctx_zeroed();
    repeated_init.r4 = 0x8000_0008;
    repeated_init.r5 = 0x8000_0040;
    repeated_init.r6 = 0x8000_0050;
    unsafe { osContInit_recomp(rdram.as_mut_ptr(), &mut repeated_init) };
    assert_eq!(&rdram[0x40..0x60], &[0x6B; 32]);
    assert_eq!(
        with_host(|host| host.controller_manager.evidence_snapshot()),
        ControllerManagerEvidenceSnapshot {
            initialized: true,
            channels: 1,
        }
    );
}

#[test]
#[should_panic(expected = "osContSetCh: channel count 5 exceeds MAXCONTROLLERS (4)")]
fn controller_manager_traps_above_maxcontrollers() {
    let mut manager = ControllerManagerState::default();
    manager.initialize();
    manager.set_channels(5);
}

/// Regression for the OoT-boot `PadSetup_Init` EXC_BAD_ACCESS: the real
/// `osContGetQuery(OSContStatus* data)` takes its ONLY argument (the
/// array pointer) in `$a0`/`ctx.r4`; the buggy prior signature read it
/// from `$a1`/`ctx.r5`, which the real call site (`funcs_55.c:2193`)
/// leaves as stale garbage, so the shim dereferenced a wild pointer.
///
/// This test wires `r4` and `r5` to two DIFFERENT, both-valid rdram
/// addresses and asserts the OSContStatus array lands at `r4`'s address
/// (and that `r5`'s address is untouched) -- so reintroducing the bug
/// (reading the pointer from `r5`) makes it fail rather than pass. It
/// also checks all four ports are filled with the exact byte-swizzled
/// values the game's own MEM_HU/MEM_BU reads recover: port 0 a present
/// standard controller (`type == 0x0005 == CONT_TYPE_NORMAL`, `errno ==
/// 0`), ports 1-3 absent (`errno == CONT_NO_RESPONSE_ERROR == 0x08`).
#[test]
fn os_cont_get_query_reads_array_pointer_from_a0_and_fills_all_ports() {
    // Fresh PIF state (default: port 0 standard, 1-3 absent).
    reset_controller_manager();
    complete_controller_poll(ControllerPollKind::Query, 4);

    let mut buf = vec![0u8; fn64_runtime::RDRAM_MMIO_WINDOW_END as usize];

    // Two distinct, both-valid vram addresses. r4 = the REAL data
    // pointer the game passes; r5 = a decoy the buggy shim would have
    // used. Kept 0x40 apart so the 0x10-byte (4 * OSContStatus) write
    // regions can't overlap.
    let data_vram: u64 = 0xFFFF_FFFF_8020_0000;
    let decoy_vram: u64 = 0xFFFF_FFFF_8020_0040;
    let data_off = RdramAddr::from_gpr(data_vram).offset() as usize;
    let decoy_off = RdramAddr::from_gpr(decoy_vram).offset() as usize;

    // Pre-poison the decoy region with a sentinel so "untouched" is a
    // real, checkable statement, not "happened to already be zero".
    for i in 0..0x10 {
        buf[decoy_off + i] = 0xAB;
    }

    let mut ctx = ctx_zeroed();
    ctx.r4 = data_vram;
    ctx.r5 = decoy_vram;
    unsafe { osContGetQuery_recomp(buf.as_mut_ptr(), &mut ctx as *mut _) };

    // Read each OSContStatus exactly as the generated game code does:
    // MEM_HU(base, 0) = *(u16*)(rdram + (base ^ 2)); MEM_BU(base, 3) =
    // *(u8*)(rdram + ((base + 3) ^ 3)) (recomp.h). Reading through the
    // same swizzle the reader uses is what makes this a faithful check
    // rather than an encoding of whatever byte order the writer chose.
    let read_type = |base: usize| -> u16 {
        let a = base ^ 2;
        u16::from_ne_bytes([buf[a], buf[a + 1]])
    };
    let read_errno = |base: usize| -> u8 { buf[(base + 3) ^ 3] };

    // Port 0: present standard controller.
    let p0 = data_off;
    assert_eq!(
        read_type(p0),
        0x0005,
        "port 0 type must read as CONT_TYPE_NORMAL (0x0005) via the game's MEM_HU"
    );
    assert_eq!(read_errno(p0), 0, "port 0 (present) has no channel error");

    // Ports 1-3: absent -> non-zero errno so PadSetup_Init skips them.
    for port in 1..4usize {
        let base = data_off + port * 4;
        assert_eq!(
            read_errno(base),
            0x08,
            "absent port {port} must report CONT_NO_RESPONSE_ERROR (0x08)"
        );
    }

    // The decoy region (r5's address) must be completely untouched --
    // proves the pointer came from r4, not r5. Under the old bug this
    // region would have been written (and r4's region left as zeros).
    for i in 0..0x10 {
        assert_eq!(
            buf[decoy_off + i],
            0xAB,
            "byte {i} at the r5/decoy address was written -- the shim read \
                 its pointer from the wrong register (the reintroduced bug)"
        );
    }
}

/// The INPUT-SEAM contract: a host harness feeds controller state via
/// `set_controller_state`, and `osContGetReadData_recomp` writes it into
/// the game's `OSContPad[MAXCONTROLLERS]` array at `$a0`/`ctx.r4`, in the
/// exact byte-swizzled layout the game's own MEM_HU/MEM_BU reads recover.
///
/// Fail-against-the-bug: it reads every field back through the SAME
/// swizzle the recompiled game uses (`button` via MEM_HU `^2`, `stick`/
/// `errno` via MEM_BU `^3`, recomp.h:104-108). A flat/unswizzled copy (the
/// prior WIP) or a wrong button bit lands the bytes at the wrong lanes and
/// this fails. It also checks the button HIGH byte carries `BTN_START`
/// (0x1000) -- the scripted-boot press -- so an endianness flip fails too.
#[test]
fn os_cont_get_read_data_writes_swizzled_input_into_pad_array() {
    // Fresh state, then feed a distinctive input on port 0: Start+A held,
    // stick pushed. (BTN_A = 0x8000, BTN_START = 0x1000 -> 0x9000.)
    reset_controller_manager();
    set_controller_state(0, 0x9000, -50, 70);
    complete_controller_poll(ControllerPollKind::Read, 4);

    let mut buf = vec![0u8; fn64_runtime::RDRAM_MMIO_WINDOW_END as usize];
    let pad_vram: u64 = 0xFFFF_FFFF_8020_0000;
    let pad_off = RdramAddr::from_gpr(pad_vram).offset() as usize;

    let mut ctx = ctx_zeroed();
    ctx.r4 = pad_vram;
    unsafe { osContGetReadData_recomp(buf.as_mut_ptr(), &mut ctx as *mut _) };

    // Read each OSContPad field EXACTLY as the recompiled game does:
    // button via MEM_HU (`^2` halfword), the s8/u8 fields via MEM_BU
    // (`^3` byte). OSContPad size = 0x06 (controller.h:132).
    let read_button = |base: usize| -> u16 {
        let a = base ^ 2;
        u16::from_ne_bytes([buf[a], buf[a + 1]])
    };
    let read_i8 = |base: usize, o: usize| -> i8 { buf[(base + o) ^ 3] as i8 };
    let read_u8 = |base: usize, o: usize| -> u8 { buf[(base + o) ^ 3] };

    // Port 0: present -> errno 0 and the exact fed input.
    let p0 = pad_off;
    assert_eq!(
        read_button(p0),
        0x9000,
        "port 0 button must read back BTN_A|BTN_START (0x9000) via the game's MEM_HU"
    );
    assert_ne!(
        read_button(p0) & 0x1000,
        0,
        "BTN_START (0x1000) must be set -- the scripted press must reach the game"
    );
    assert_eq!(read_i8(p0, 2), -50, "stick_x");
    assert_eq!(read_i8(p0, 3), 70, "stick_y");
    assert_eq!(read_u8(p0, 4), 0, "port 0 (present) errno == 0");

    // Ports 1-3: absent -> nonzero errno so the game ignores them.
    for port in 1..MAXCONTROLLERS {
        let base = pad_off + port * 6;
        assert_eq!(
            read_u8(base, 4),
            CONT_NO_RESPONSE_ERROR,
            "absent port {port} errno must be CONT_NO_RESPONSE_ERROR (0x08)"
        );
        assert_eq!(read_button(base), 0, "absent port {port} button zeroed");
    }
}

#[test]
fn controller_read_is_unavailable_before_deadline_and_latched_after_completion() {
    reset_controller_manager();
    initialize_controller_manager_for_test(1);
    set_controller_state(0, 0x9000, -50, 70);
    let queue = RdramAddr::from_offset(8);
    with_executor(|exec| {
        exec.create_mesg_queue(queue, 1);
        exec.set_event_mesg(OS_EVENT_SI, queue, 0xCAFE);
    });
    start_controller_poll(queue, ControllerPollKind::Read, 1).unwrap();

    let pending_evidence = with_host(|host| host.device_fabric.evidence_snapshot());
    assert!(matches!(
        pending_evidence
            .pending_si
            .expect("controller read is pending in DeviceState evidence"),
        fn64_runtime::PendingSiSnapshot::Dma {
            request: fn64_runtime::SiDmaRequest {
                kind: fn64_runtime::SiDmaKind::ControllerRead,
                ..
            },
            ..
        }
    ));
    let staged = pending_evidence.pif_ram;
    let premature = std::panic::catch_unwind(|| {
        completed_controller_channels(&staged, ControllerPollKind::Read)
    })
    .expect_err("a live SI transaction must not expose controller data");
    let message = premature
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| premature.downcast_ref::<&str>().copied())
        .expect("premature Controller Manager read panic has context");
    assert!(message.contains("before the SI/PIF transaction completed"));

    crate::advance_virtual_time(crate::next_device_deadline().unwrap());
    // Input changes after byte commit belong to the next poll, not this
    // already-completed packet.
    set_controller_state(0, 0x4000, 12, -34);
    let mut rdram = vec![0xA5; 0x20];
    let mut get = ctx_zeroed();
    get.r4 = 0x8000_0010;
    unsafe { osContGetReadData_recomp(rdram.as_mut_ptr(), &mut get) };
    let view = fn64_runtime::RdramView::from_storage(&rdram);
    assert_eq!(view.read_u16(RdramAddr::from_offset(0x10)), 0x9000);
    assert_eq!(view.read_u8(RdramAddr::from_offset(0x12)) as i8, -50);
    assert_eq!(view.read_u8(RdramAddr::from_offset(0x13)) as i8, 70);
}

#[test]
fn sustained_controller_reads_publish_each_poll_once_with_fresh_input() {
    reset_controller_manager();
    initialize_controller_manager_for_test(1);
    let queue = RdramAddr::from_offset(8);
    with_executor(|exec| {
        exec.create_mesg_queue(queue, 1);
        exec.set_event_mesg(OS_EVENT_SI, queue, 0xCAFE);
    });
    let mut rdram = vec![0u8; 0x40];

    for (buttons, stick_x, stick_y) in [(0x8000, 11, -12), (0x4000, -21, 22)] {
        set_controller_state(0, buttons, stick_x, stick_y);
        start_controller_poll(queue, ControllerPollKind::Read, 1).unwrap();
        crate::advance_virtual_time(crate::next_device_deadline().unwrap());
        assert_eq!(
            with_executor(|exec| exec.recv_mesg(999, queue, false)),
            fn64_runtime::RecvMesgOutcome::Delivered(0xCAFE)
        );

        let mut get = ctx_zeroed();
        get.r4 = 0x8000_0020;
        unsafe { osContGetReadData_recomp(rdram.as_mut_ptr(), &mut get) };
        let view = fn64_runtime::RdramView::from_storage(&rdram);
        assert_eq!(view.read_u16(RdramAddr::from_offset(0x20)), buttons);
        assert_eq!(view.read_u8(RdramAddr::from_offset(0x22)) as i8, stick_x);
        assert_eq!(view.read_u8(RdramAddr::from_offset(0x23)) as i8, stick_y);
    }
}

#[test]
fn controller_read_latches_start_channel_prefix() {
    reset_controller_manager();
    initialize_controller_manager_for_test(1);
    set_controller_port_state(1, fn64_runtime::PortState::StandardControllerNoPak);
    set_controller_state(1, 0x8000, 5, 6);
    let queue = RdramAddr::from_offset(8);
    with_executor(|exec| {
        exec.create_mesg_queue(queue, 1);
        exec.set_event_mesg(OS_EVENT_SI, queue, 0xCAFE);
    });
    start_controller_poll(queue, ControllerPollKind::Read, 1).unwrap();
    with_host(|host| host.controller_manager.set_channels(2));
    crate::advance_virtual_time(crate::next_device_deadline().unwrap());

    let mut rdram = vec![0xA5; 0x30];
    let mut get = ctx_zeroed();
    get.r4 = 0x8000_0010;
    unsafe { osContGetReadData_recomp(rdram.as_mut_ptr(), &mut get) };
    let view = fn64_runtime::RdramView::from_storage(&rdram);
    assert!((0..6).any(|offset| view.read_u8(RdramAddr::from_offset(0x10 + offset)) != 0xA5));
    assert!((6..12).all(|offset| view.read_u8(RdramAddr::from_offset(0x10 + offset)) == 0xA5));
}

#[test]
fn high_level_input_evidence_excludes_voice_ports() {
    reset_controller_manager();
    load_rom(vec![0; 0x100]);
    set_controller_port_state(0, fn64_runtime::PortState::VoiceRecognitionUnit);
    set_controller_port_state(1, fn64_runtime::PortState::StandardControllerNoPak);
    complete_controller_poll(ControllerPollKind::Read, 4);

    let mut rdram = vec![0u8; 0x40];
    let mut ctx = ctx_zeroed();
    ctx.r4 = 0x8000_0000;
    unsafe { osContGetReadData_recomp(rdram.as_mut_ptr(), &mut ctx) };

    assert_eq!(
        crate::copy_controller_operations(),
        vec![fn64_runtime::ControllerOperationEvent {
            at: Cycles::new(crate::sim_time()),
            port: 1,
            device: fn64_runtime::ControllerOperationDevice::StandardController,
            operation: fn64_runtime::ControllerOperationKind::Read,
        }]
    );
}

/// `__osSiRawStartDma_recomp` is real this wave (replacing the prior
/// loud trap) -- verifies a port-0 status-query channel (tx_size=1,
/// rx_size=3) gets `PifModel::query_response(0)`'s real bytes written
/// back, and that an absent port (1) gets the PIF no-response bit.
#[test]
fn os_si_raw_start_dma_fills_real_pif_query_responses() {
    let mut rdram = vec![0u8; 64];
    {
        let mut view = fn64_runtime::RdramViewMut::from_storage(&mut rdram);
        // Channel 0: tx_size=1, rx_size=3, cmd=0xFF (query), 1 tx byte,
        // then 3 response bytes to be filled at offset 3..6.
        view.write_u8(RdramAddr::from_offset(0), 1);
        view.write_u8(RdramAddr::from_offset(1), 3);
        view.write_u8(RdramAddr::from_offset(2), 0xFF);
        view.write_u8(RdramAddr::from_offset(3), 0);
        // Channel 1 starts after channel 0's three response bytes.
        view.write_u8(RdramAddr::from_offset(6), 1);
        view.write_u8(RdramAddr::from_offset(7), 3);
        view.write_u8(RdramAddr::from_offset(8), 0xFF);
        view.write_u8(RdramAddr::from_offset(9), 0);
        view.write_u8(RdramAddr::from_offset(12), 0xFE);
        view.write_u8(RdramAddr::from_offset(63), 0x01);
    }

    let mut ctx = ctx_zeroed();
    ctx.r4 = 1; // OS_WRITE: DRAM -> PIF, then execute the command block.
    ctx.r5 = 0x8000_0000; // dramAddr vram -> rdram offset 0
    unsafe { __osSiRawStartDma_recomp(rdram.as_mut_ptr(), &mut ctx as *mut _) };
    assert_eq!(ctx.r2, 0);
    crate::advance_virtual_time(crate::next_device_deadline().unwrap());

    ctx.r4 = 0; // OS_READ: PIF -> DRAM response copy.
    unsafe { __osSiRawStartDma_recomp(rdram.as_mut_ptr(), &mut ctx as *mut _) };
    crate::advance_virtual_time(crate::next_device_deadline().unwrap());

    // Port 0: standard controller, no pak, not absent.
    let view = fn64_runtime::RdramView::from_storage(&rdram);
    assert_eq!(
        (3..6)
            .map(|offset| view.read_u8(RdramAddr::from_offset(offset)))
            .collect::<Vec<_>>(),
        vec![0x05, 0x00, 0x00]
    );
    // Port 1: no response, so its receive bytes stay as the guest wrote them.
    assert_eq!(
        view.read_u8(RdramAddr::from_offset(7)),
        3 | PIF_CHANNEL_NO_RESPONSE
    );
    assert!((9..12).all(|offset| view.read_u8(RdramAddr::from_offset(offset)) == 0));
}

#[test]
fn raw_status_marks_absent_ports_and_tracks_reattachment_on_repeat_reads() {
    use fn64_runtime::PortState::{Absent, StandardControllerNoPak};

    const PRESENT: (u8, [u8; 3]) = (3, [0x05, 0x00, 0x00]);
    let sentinel = |port: usize| std::array::from_fn(|i| 0xA1 + (port * 0x10 + i) as u8);
    let no_response = |payload: [u8; 3]| (3 | PIF_CHANNEL_NO_RESPONSE, payload);
    let channels = |rdram: &[u8]| -> [(u8, [u8; 3]); 4] {
        std::array::from_fn(|port| {
            let bytes = read_logical_bytes(rdram, port as u32 * 6, 6);
            (bytes[1], bytes[3..].try_into().unwrap())
        })
    };

    for command in [0x00, 0xFF] {
        // The PIF drops both flag bits a guest leaves in the RX length.
        for guest_flags in [0x00, 0x40, 0x80, 0xC0] {
            reset_controller_manager();
            load_rom(vec![0; 0x100]);
            let mut packet = [0u8; 64];
            for port in 0..4 {
                let channel = &mut packet[port * 6..][..6];
                channel[..3].copy_from_slice(&[1, 3 | guest_flags, command]);
                channel[3..].copy_from_slice(&sentinel(port));
            }
            packet[24] = 0xFE;
            let mut rdram = vec![0; 64];
            write_logical_bytes(&mut rdram, 0, &packet);

            raw_si_round_trip(&mut rdram);
            let first = [
                PRESENT,
                no_response(sentinel(1)),
                no_response(sentinel(2)),
                no_response(sentinel(3)),
            ];
            assert_eq!(channels(&rdram), first, "command {command:#04x}");
            raw_si_read(&mut rdram);
            assert_eq!(channels(&rdram), first, "repeat read of {command:#04x}");

            set_controller_port_state(2, StandardControllerNoPak);
            raw_si_read(&mut rdram);
            let attached = [first[0], first[1], PRESENT, first[3]];
            assert_eq!(channels(&rdram), attached, "attach under {command:#04x}");

            set_controller_port_state(0, Absent);
            set_controller_port_state(2, Absent);
            raw_si_read(&mut rdram);
            let detached = [
                no_response(PRESENT.1),
                first[1],
                no_response(PRESENT.1),
                first[3],
            ];
            assert_eq!(channels(&rdram), detached, "detach under {command:#04x}");

            set_controller_port_state(0, StandardControllerNoPak);
            raw_si_read(&mut rdram);
            let reattached = [PRESENT, detached[1], detached[2], detached[3]];
            assert_eq!(channels(&rdram), reattached, "reattach under {command:#04x}");
        }
    }
}

#[test]
fn raw_pif_records_operations_but_not_accessory_probes() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    load_rom(vec![0; 0x100]);
    set_controller_port_state(0, fn64_runtime::PortState::StandardControllerNoPak);

    let mut input = [0u8; 64];
    input[0] = 1;
    input[1] = 4;
    input[2] = 0x01;
    input[7] = 0xfe;
    let input_observations = crate::pi::with_pi_dma("raw controller input", |pi_dma| {
        execute_controller_pif(Cycles::new(11), &mut input, pi_dma)
    });
    assert_eq!(
        input_observations.controller_operations,
        vec![fn64_runtime::ControllerOperationEvent {
            at: Cycles::new(11),
            port: 0,
            device: fn64_runtime::ControllerOperationDevice::StandardController,
            operation: fn64_runtime::ControllerOperationKind::Read,
        }]
    );

    set_controller_port_state(0, fn64_runtime::PortState::StandardControllerRumblePak);
    let encoded_probe =
        ACCESSORY_ADDR_RUMBLE_PROBE | u16::from(accessory_address_crc(ACCESSORY_ADDR_RUMBLE_PROBE));
    let mut probe = [0u8; 64];
    probe[0] = 3;
    probe[1] = 33;
    probe[2] = 0x02;
    probe[3..5].copy_from_slice(&encoded_probe.to_be_bytes());
    probe[38] = 0xfe;
    let mut invalid = probe;
    invalid[4] ^= 1;
    invalid[5..38].fill(0xaa);
    crate::pi::with_pi_dma("bad accessory CRC", |dma| {
        execute_controller_pif(Cycles::new(12), &mut invalid, dma)
    });
    assert_eq!(invalid[5..37], [0; 32]);
    assert_eq!(invalid[37], 0xff);
    let probe_observations = crate::pi::with_pi_dma("raw Rumble Pak probe", |pi_dma| {
        execute_controller_pif(Cycles::new(12), &mut probe, pi_dma)
    });
    assert!(probe_observations.controller_operations.is_empty());

    let encoded_motor =
        ACCESSORY_ADDR_RUMBLE_MOTOR | u16::from(accessory_address_crc(ACCESSORY_ADDR_RUMBLE_MOTOR));
    let mut motor = [0u8; 64];
    motor[0] = 35;
    motor[1] = 1;
    motor[2] = 0x03;
    motor[3..5].copy_from_slice(&encoded_motor.to_be_bytes());
    motor[5..37].fill(1);
    motor[38] = 0xfe;
    let motor_observations = crate::pi::with_pi_dma("raw Rumble Pak motor", |pi_dma| {
        execute_controller_pif(Cycles::new(13), &mut motor, pi_dma)
    });
    assert_eq!(
        motor_observations.controller_operations,
        vec![fn64_runtime::ControllerOperationEvent {
            at: Cycles::new(13),
            port: 0,
            device: fn64_runtime::ControllerOperationDevice::RumblePak,
            operation: fn64_runtime::ControllerOperationKind::Control,
        }]
    );

    set_controller_port_state(0, fn64_runtime::PortState::StandardControllerTransferPak);
    let mut gb_rom = vec![0xff; 0x8000];
    gb_rom[0x147] = 0;
    insert_transfer_pak_cartridge(0, gb_rom, None).unwrap();
    let mut transfer = [0u8; 64];
    transfer[0] = 3;
    transfer[1] = 33;
    transfer[2] = 0x02;
    transfer[3..5].copy_from_slice(&encoded_probe.to_be_bytes());
    transfer[38] = 0xfe;
    let transfer_observations = crate::pi::with_pi_dma("raw Transfer Pak read", |pi_dma| {
        execute_controller_pif(Cycles::new(14), &mut transfer, pi_dma)
    });
    assert_eq!(
        transfer_observations.controller_operations,
        vec![fn64_runtime::ControllerOperationEvent {
            at: Cycles::new(14),
            port: 0,
            device: fn64_runtime::ControllerOperationDevice::TransferPak,
            operation: fn64_runtime::ControllerOperationKind::Read,
        }]
    );
}

#[test]
fn raw_voice_info_and_high_level_init_share_readiness_state() {
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    load_rom(vec![0; 0x100]);
    set_controller_port_state(0, fn64_runtime::PortState::VoiceRecognitionUnit);

    let query = || {
        let mut packet = [0u8; 64];
        packet[0] = 1;
        packet[1] = 3;
        packet[2] = 0x00;
        packet[6] = 0xFE;
        packet
    };

    let mut before = query();
    crate::pi::with_pi_dma("raw Voice pre-init Info", |pi_dma| {
        execute_controller_pif(Cycles::ZERO, &mut before, pi_dma)
    });
    assert_eq!(&before[3..6], &[0x00, 0x01, 0x00]);

    let mut rdram = vec![0u8; 0x100];
    let mut init = ctx_zeroed();
    init.r4 = 0x8000_0020;
    init.r5 = 0x8000_0040;
    init.r6 = 0;
    unsafe { crate::voice::osVoiceInit_recomp(rdram.as_mut_ptr(), &mut init) };
    assert_eq!(init.r2, 0);

    let mut after = query();
    crate::pi::with_pi_dma("raw Voice post-init Info", |pi_dma| {
        execute_controller_pif(Cycles::ZERO, &mut after, pi_dma)
    });
    assert_eq!(&after[3..6], &[0x00, 0x01, 0x01]);
}

#[test]
fn raw_voice_captured_initialization_sequence_reaches_shared_readiness() {
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    load_rom(vec![0; 0x100]);
    set_controller_port_state(0, fn64_runtime::PortState::VoiceRecognitionUnit);

    let run = |packet: &mut [u8; 64]| {
        crate::pi::with_pi_dma("raw Voice initialization", |pi_dma| {
            execute_controller_pif(Cycles::new(17), packet, pi_dma)
        });
    };
    for (tx, rx, command) in [(3, 1, 0x0d), (7, 1, 0x0c), (3, 37, 0x09)] {
        let mut packet = [0; 64];
        packet[..5].copy_from_slice(&[tx, rx, command, 0, 1]);
        packet[2 + usize::from(tx + rx)] = 0xfe;
        run(&mut packet);
        assert_eq!(packet[1], rx | 0x40);
    }
    for encoded_address in [0x1E0Cu16, 0x6E07, 0x080E, 0x5618, 0x030F] {
        let mut packet = [0u8; 64];
        packet[0] = 3;
        packet[1] = 1;
        packet[2] = 0x0D;
        packet[3..5].copy_from_slice(&encoded_address.to_be_bytes());
        packet[6] = 0xFE;
        run(&mut packet);
        assert_eq!(packet[5], 0);
    }
    assert_eq!(
        with_executor(|exec| exec
            .voice_unit(0)
            .unwrap()
            .evidence_snapshot()
            .raw_init_step),
        5
    );

    let mut finish = [0u8; 64];
    finish[0] = 7;
    finish[1] = 1;
    finish[2] = 0x0C;
    finish[5..9].copy_from_slice(&[0x00, 0x00, 0x01, 0x00]);
    finish[10] = 0xFE;
    run(&mut finish);
    assert_eq!(finish[9], 0x97);
    assert!(with_executor(|exec| exec
        .voice_unit(0)
        .unwrap()
        .initialized()));
}

#[test]
fn joybus_crc_matches_public_voice_capture_vectors() {
    assert_eq!(joybus_data_crc(&[0x00, 0x00, 0x01, 0x00]), 0x97);
    assert_eq!(joybus_data_crc(&[0x02, 0x00, 0x3B, 0x00]), 0xF9);
    assert_eq!(joybus_data_crc(&[0x05, 0x00, 0x00, 0x00]), 0x4E);
    assert_eq!(joybus_data_crc(&[0x00, 0x00, 0x06, 0x00]), 0x78);
    assert_eq!(joybus_data_crc(&[0x01, 0x00]), 0x97);
    assert_eq!(joybus_data_crc(&[0x05, 0x00]), 0x44);
}

#[test]
fn raw_voice_status_clear_and_start_share_high_level_state() {
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    load_rom(vec![0; 0x100]);
    set_controller_port_state(0, fn64_runtime::PortState::VoiceRecognitionUnit);

    let run = |packet: &mut [u8; 64]| {
        crate::pi::with_pi_dma("raw Voice state convergence", |pi_dma| {
            execute_controller_pif(Cycles::new(23), packet, pi_dma)
        });
    };
    let status_packet = || {
        let mut packet = [0u8; 64];
        packet[0] = 3;
        packet[1] = 3;
        packet[2] = 0x0B;
        packet[8] = 0xFE;
        packet
    };

    let mut pre_init = status_packet();
    run(&mut pre_init);
    assert_eq!(&pre_init[5..8], &[0x01, 0x00, 0x97]);

    let mut rdram = vec![0u8; 0x100];
    let mut init = ctx_zeroed();
    init.r4 = 0x8000_0020;
    init.r5 = 0x8000_0040;
    init.r6 = 0;
    unsafe { crate::voice::osVoiceInit_recomp(rdram.as_mut_ptr(), &mut init) };
    assert_eq!(init.r2, 0);

    let mut ready = status_packet();
    run(&mut ready);
    assert_eq!(&ready[5..8], &[0x00, 0x00, 0x00]);

    let mut clear = [0u8; 64];
    clear[0] = 7;
    clear[1] = 1;
    clear[2] = 0x0C;
    clear[5..9].copy_from_slice(&[0x02, 0x00, 0x01, 0x00]);
    clear[10] = 0xFE;
    run(&mut clear);
    assert_eq!(clear[9], joybus_data_crc(&[0x02, 0x00, 0x01, 0x00]));
    assert_eq!(
        with_executor(|exec| exec
            .voice_unit(0)
            .unwrap()
            .evidence_snapshot()
            .expected_words),
        Some(1)
    );

    let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram.as_mut_ptr()) };
    for (index, byte) in b"voice\0".iter().copied().enumerate() {
        unsafe {
            storage.write_u8(RdramAddr::from_offset(0x80 + index as u32), byte);
        }
    }
    let mut word = ctx_zeroed();
    word.r4 = 0x8000_0040;
    word.r5 = 0x8000_0080;
    unsafe { crate::voice::osVoiceSetWord_recomp(rdram.as_mut_ptr(), &mut word) };
    assert_eq!(word.r2, 0);

    let mut start = [0u8; 64];
    start[0] = 7;
    start[1] = 1;
    start[2] = 0x0C;
    start[5..9].copy_from_slice(&[0x00, 0x00, 0x06, 0x00]);
    start[10] = 0xFE;
    run(&mut start);
    assert_eq!(start[9], 0x78);

    let mut get = ctx_zeroed();
    get.r4 = 0x8000_0040;
    get.r5 = 0x8000_00C0;
    unsafe { crate::voice::osVoiceGetReadData_recomp(rdram.as_mut_ptr(), &mut get) };
    assert_ne!(get.r2, 0);
    assert_eq!(
        unsafe { storage.read_u8(RdramAddr::from_offset(0x4C)) },
        fn64_runtime::voice::VOICE_STATUS_START
    );

    let mut started = status_packet();
    run(&mut started);
    assert_eq!(&started[5..8], &[0x01, 0x00, 0x97]);

    crate::voice::mark_voice_detected(0);
    let mut busy = status_packet();
    run(&mut busy);
    assert_eq!(&busy[5..8], &[0x05, 0x00, 0x44]);

    crate::voice::inject_voice_result(0, fn64_runtime::VoiceData::default());
    let mut ended = status_packet();
    run(&mut ended);
    assert_eq!(&ended[5..8], &[0x07, 0x00, joybus_data_crc(&[0x07, 0x00])]);

    let mut stop = [0u8; 64];
    stop[0] = 7;
    stop[1] = 1;
    stop[2] = 0x0C;
    stop[5..9].copy_from_slice(&[0x05, 0x00, 0x00, 0x00]);
    stop[10] = 0xFE;
    run(&mut stop);
    assert_eq!(stop[9], 0x4E);
    let mut canceled = status_packet();
    run(&mut canceled);
    assert_eq!(
        &canceled[5..8],
        &[0x03, 0x00, joybus_data_crc(&[0x03, 0x00])]
    );
}

#[test]
fn raw_voice_result_matches_public_capture_layout_and_consumes_shared_result() {
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    load_rom(vec![0; 0x100]);
    set_controller_port_state(0, fn64_runtime::PortState::VoiceRecognitionUnit);
    with_executor(|exec| {
        let voice = exec.voice_unit_mut(0).unwrap();
        voice.initialize();
        voice.clear_dictionary(1).unwrap();
        voice.set_word(b"capture").unwrap();
        voice.start().unwrap();
        voice
            .inject_result(fn64_runtime::VoiceData {
                warning: 0,
                answer_num: 2,
                voice_level: 0x059D,
                voice_sn: 0x077C,
                voice_time: 0x04B0,
                answer: [0, 4, 0x10, 0x14, 5],
                distance: [0x0477, 0x04CC, 0x04F9, 0x0503, 0x0512],
            })
            .unwrap();
    });

    let mut packet = [0u8; 64];
    packet[0] = 3;
    packet[1] = 37;
    packet[2] = 0x09;
    packet[42] = 0xFE;
    let observations = crate::pi::with_pi_dma("raw Voice result", |pi_dma| {
        execute_controller_pif(Cycles::new(29), &mut packet, pi_dma)
    });
    assert_eq!(
        observations.controller_operations,
        vec![fn64_runtime::ControllerOperationEvent {
            at: Cycles::new(29),
            port: 0,
            device: fn64_runtime::ControllerOperationDevice::VoiceRecognitionUnit,
            operation: fn64_runtime::ControllerOperationKind::Read,
        }]
    );
    assert_eq!(
        &packet[5..42],
        &[
            0x80, 0x00, 0x0F, 0x00, 0x00, 0x00, 0x02, 0x00, 0x9D, 0x05, 0x7C, 0x07, 0xB0, 0x04,
            0x00, 0x00, 0x77, 0x04, 0x04, 0x00, 0xCC, 0x04, 0x10, 0x00, 0xF9, 0x04, 0x14, 0x00,
            0x03, 0x05, 0x05, 0x00, 0x12, 0x05, 0x40, 0x00, 0x97,
        ]
    );
    assert_eq!(
        with_executor(|exec| exec.voice_unit(0).unwrap().status()),
        fn64_runtime::voice::VOICE_STATUS_READY
    );
}

#[test]
fn unestablished_raw_voice_payload_records_a_typed_loud_trap() {
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    load_rom(vec![0; 0x100]);
    set_controller_port_state(0, fn64_runtime::PortState::VoiceRecognitionUnit);
    fn64_runtime::arm_unsupported_events(None).unwrap();

    let mut packet = [0u8; 64];
    packet[0] = 7;
    packet[1] = 1;
    packet[2] = 0x0C;
    packet[5..9].copy_from_slice(&[0x00, 0x00, 0x07, 0x00]);
    packet[10] = 0xFE;
    let trapped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::pi::with_pi_dma("unsupported raw Voice payload", |pi_dma| {
            execute_controller_pif(Cycles::new(41), &mut packet, pi_dma)
        });
    }));
    assert!(trapped.is_err());

    let events = fn64_runtime::copy_unsupported_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].subsystem, fn64_runtime::UnsupportedSubsystem::Abi);
    assert_eq!(events[0].operation, "abi.si.voice-command-0c");
    assert_eq!(events[0].guest_cycle, Some(Cycles::new(41)));
    assert_eq!(
        events[0].disposition,
        fn64_runtime::UnsupportedDisposition::LoudTrap
    );
    assert!(events[0].context.contains("00 00 07 00"));
    fn64_runtime::complete_unsupported_observation(Cycles::new(41), &"0".repeat(64));
}

#[test]
fn voice_accessory_read_and_write_record_typed_loud_traps() {
    let cases = [
        (
            0x02,
            3,
            33,
            "abi.si.voice-command-02",
            "standard accessory-read packet",
        ),
        (
            0x03,
            35,
            1,
            "abi.si.voice-command-03",
            "standard accessory-write packet",
        ),
    ];

    for (command, tx_size, rx_size, operation, detail) in cases {
        with_executor(|exec| *exec = fn64_runtime::Executor::new());
        load_rom(vec![0; 0x100]);
        set_controller_port_state(0, fn64_runtime::PortState::VoiceRecognitionUnit);
        fn64_runtime::arm_unsupported_events(None).unwrap();

        let mut packet = [0u8; 64];
        packet[0] = tx_size;
        packet[1] = rx_size;
        packet[2] = command;
        // Address zero has the public accessory-address CRC zero. The
        // write case's remaining 32 transmit bytes are already zero.
        let next = 2 + usize::from(tx_size) + usize::from(rx_size);
        packet[next] = 0xFE;
        let cycle = Cycles::new(50 + u64::from(command));
        let trapped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::pi::with_pi_dma("unsupported Voice accessory packet", |pi_dma| {
                execute_controller_pif(cycle, &mut packet, pi_dma)
            });
        }));
        assert!(trapped.is_err());

        let events = fn64_runtime::copy_unsupported_events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].subsystem, fn64_runtime::UnsupportedSubsystem::Abi);
        assert_eq!(events[0].operation, operation);
        assert_eq!(events[0].guest_cycle, Some(cycle));
        assert_eq!(
            events[0].disposition,
            fn64_runtime::UnsupportedDisposition::LoudTrap
        );
        assert!(events[0]
            .context
            .contains(&format!("command {command:#04x}")));
        assert!(events[0].context.contains("channel 0"));
        assert!(events[0].context.contains(detail));
        fn64_runtime::complete_unsupported_observation(cycle, &"1".repeat(64));
    }
}

fn run_joybus_frame(now: Cycles, packet: &mut [u8; 64]) {
    crate::pi::with_pi_dma("raw Joybus frame test", |pi_dma| {
        execute_controller_pif(now, packet, pi_dma)
    });
}

/// Provenance: n64brew PIF-NUS "RX byte: special flags" -- a command the
/// device does not understand is a timeout, 0x40.
#[test]
fn unmodeled_raw_pif_command_flags_its_channel_and_later_channels_still_run() {
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    load_rom(vec![0; 0x100]);
    set_controller_port_state(0, fn64_runtime::PortState::StandardControllerNoPak);
    set_controller_port_state(1, fn64_runtime::PortState::StandardControllerNoPak);
    set_controller_state(1, 0x9000, 12, -34);
    fn64_runtime::arm_unsupported_events(None).unwrap();

    let mut packet = [0u8; 64];
    packet[..5].copy_from_slice(&[1, 2, 0x7E, 0xA5, 0x5A]);
    packet[5..8].copy_from_slice(&[1, 4, 0x01]);
    packet[12] = 0xFE;
    packet[PIF_CONTROLLER_CONTROL] = 0x01;
    let cycle = Cycles::new(73);
    run_joybus_frame(cycle, &mut packet);

    assert_eq!(packet[..5], [1, 0x42, 0x7E, 0xA5, 0x5A]);
    assert_eq!(packet[5..12], [1, 4, 0x01, 0x90, 0x00, 12, (-34i8) as u8]);
    assert_eq!(packet[PIF_CONTROLLER_CONTROL], 0);

    let events = fn64_runtime::copy_unsupported_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].subsystem, fn64_runtime::UnsupportedSubsystem::Abi);
    assert_eq!(events[0].operation, "abi.si.pif-command-7e");
    assert_eq!(events[0].guest_cycle, Some(cycle));
    assert_eq!(
        events[0].disposition,
        fn64_runtime::UnsupportedDisposition::ReturnedError
    );
    assert!(events[0]
        .context
        .contains("SI PIF command 0x7e on channel 0 with tx=1 rx=2"));
    fn64_runtime::reset_unsupported_events();
}

#[test]
fn rejected_raw_pif_command_without_a_device_reports_no_response() {
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    load_rom(vec![0; 0x100]);
    fn64_runtime::arm_unsupported_events(None).unwrap();
    for port in 0..MAXCONTROLLERS {
        set_controller_port_state(port, fn64_runtime::PortState::Absent);
    }
    // Ports 0 and 1, then the cartridge channel with no EEPROM.
    let mut packet = [0u8; 64];
    packet[..4].copy_from_slice(&[1, 1, 0x7E, 0xA5]);
    packet[4..10].copy_from_slice(&[1, 3, 0x01, 0xA5, 0xA5, 0xA5]);
    packet[12..16].copy_from_slice(&[1, 1, 0x06, 0xA5]);
    packet[16] = 0xFE;
    let mut expected = packet;
    for rx in [1, 5, 13] {
        expected[rx] |= 0x80;
    }
    run_joybus_frame(Cycles::ZERO, &mut packet);
    assert_eq!(packet, expected);
    assert!(fn64_runtime::copy_unsupported_events().is_empty());
    fn64_runtime::reset_unsupported_events();
}

/// Every modeled command, with TX and RX each one short and one long, on a
/// device that answers its correct shape.
#[test]
fn unexpected_raw_pif_lengths_set_the_timeout_flag_and_leave_the_reply_alone() {
    use fn64_runtime::PortState::{StandardControllerRumblePak, VoiceRecognitionUnit};
    let cases = [
        (0x00, 1, 3, StandardControllerRumblePak),
        (0xFF, 1, 3, StandardControllerRumblePak),
        (0x01, 1, 4, StandardControllerRumblePak),
        (0x02, 3, 33, StandardControllerRumblePak),
        (0x03, 35, 1, StandardControllerRumblePak),
        (0x02, 3, 33, VoiceRecognitionUnit),
        (0x03, 35, 1, VoiceRecognitionUnit),
        (0x09, 3, 37, VoiceRecognitionUnit),
        (0x0B, 3, 3, VoiceRecognitionUnit),
        (0x0C, 7, 1, VoiceRecognitionUnit),
        (0x0D, 3, 1, VoiceRecognitionUnit),
    ];
    for (command, tx, rx, state) in cases {
        for (tx, rx) in [(tx - 1, rx), (tx + 1, rx), (tx, rx - 1), (tx, rx + 1)] {
            if tx == 0 {
                continue;
            }
            with_executor(|exec| *exec = fn64_runtime::Executor::new());
            load_rom(vec![0; 0x100]);
            set_controller_port_state(0, state);
            set_controller_port_state(1, fn64_runtime::PortState::StandardControllerNoPak);
            set_controller_state(1, 0x8000, 1, 2);

            let next = 2 + usize::from(tx) + usize::from(rx);
            let mut packet = [0xA5u8; 64];
            packet[..3].copy_from_slice(&[tx, rx, command]);
            packet[next..next + 3].copy_from_slice(&[1, 4, 0x01]);
            packet[next + 7] = 0xFE;
            packet[PIF_CONTROLLER_CONTROL] = 0;
            let mut expected = packet;
            expected[1] |= 0x40;
            expected[next + 3..next + 7].copy_from_slice(&[0x80, 0x00, 1, 2]);
            run_joybus_frame(Cycles::ZERO, &mut packet);
            assert_eq!(packet, expected, "command {command:#04x} tx={tx} rx={rx}");
        }
    }
}

#[test]
fn raw_eeprom_and_high_level_shims_share_one_backing_store() {
    install_eeprom(fn64_runtime::SaveType::Eeprom4k);
    let mut rdram = vec![0u8; 0x200];
    let raw_payload = [0x10, 0x21, 0x32, 0x43, 0x54, 0x65, 0x76, 0x87];

    let mut raw_write = vec![0; 18];
    raw_write[4] = 10;
    raw_write[5] = 1;
    raw_write[6] = 0x05;
    raw_write[7] = 7;
    raw_write[8..16].copy_from_slice(&raw_payload);
    raw_write[17] = 0xFE;
    write_logical_bytes(&mut rdram, 0, &raw_write);
    raw_si_round_trip(&mut rdram);
    assert_eq!(read_logical_bytes(&rdram, 16, 1), vec![0]);

    let mut high_read = ctx_zeroed();
    high_read.r5 = 7;
    high_read.r6 = 0x8000_0080;
    unsafe { crate::save::osEepromRead_recomp(rdram.as_mut_ptr(), &mut high_read) };
    assert_eq!(high_read.r2, 0);
    assert_eq!(read_logical_bytes(&rdram, 0x80, 8), raw_payload);

    let shim_payload = [0xF8, 0xE7, 0xD6, 0xC5, 0xB4, 0xA3, 0x92, 0x81];
    write_logical_bytes(&mut rdram, 0xA0, &shim_payload);
    let mut high_write = ctx_zeroed();
    high_write.r5 = 7;
    high_write.r6 = 0x8000_00A0;
    unsafe { crate::save::osEepromWrite_recomp(rdram.as_mut_ptr(), &mut high_write) };
    assert_eq!(high_write.r2, 0);
    crate::advance_virtual_time(
        crate::sim_time().saturating_add(fn64_runtime::EEPROM_WRITE_CYCLES.get()),
    );

    let mut raw_read = vec![0; 17];
    raw_read[4] = 2;
    raw_read[5] = 8;
    raw_read[6] = 0x04;
    raw_read[7] = 7;
    raw_read[16] = 0xFE;
    write_logical_bytes(&mut rdram, 0, &raw_read);
    raw_si_round_trip(&mut rdram);
    assert_eq!(read_logical_bytes(&rdram, 8, 8), shim_payload);
    let operations = crate::copy_save_operations();
    assert_eq!(operations.len(), 4);
    assert_eq!(
        operations
            .iter()
            .map(|event| event.operation)
            .collect::<Vec<_>>(),
        vec![
            fn64_runtime::SaveOperationKind::Write,
            fn64_runtime::SaveOperationKind::Read,
            fn64_runtime::SaveOperationKind::Write,
            fn64_runtime::SaveOperationKind::Read,
        ]
    );
    assert!(operations.iter().all(|event| {
        event.device == fn64_runtime::SaveType::Eeprom4k
            && event.offset == 7 * EEPROM_BLOCK_BYTES as u32
            && event.len == EEPROM_BLOCK_BYTES as u32
    }));
}

#[test]
fn same_cycle_eeprom_maturity_pfs_and_eeprom_read_keep_wire_order() {
    install_eeprom(fn64_runtime::SaveType::Eeprom4k);
    set_controller_port_state(0, fn64_runtime::PortState::StandardControllerControllerPak);
    let deadline = crate::pi::with_pi_dma("same-cycle raw save ordering", |pi_dma| {
        pi_dma
            .start_eeprom_write(Cycles::ZERO, 1, [0x5a; EEPROM_BLOCK_BYTES])
            .unwrap()
    });
    // Pin SI latency to 1 cycle so the round trip's read lands on the exact
    // EEPROM maturity cycle under test.
    with_host(|host| host.device_fabric.set_si_latency(Cycles::new(1)));
    crate::advance_virtual_time(deadline.get() - 2);

    let mut packet = [0u8; 64];
    let pak_address = 0u16;
    let encoded = pak_address | u16::from(accessory_address_crc(pak_address));
    packet[0] = 3;
    packet[1] = 33;
    packet[2] = 0x02;
    packet[3..5].copy_from_slice(&encoded.to_be_bytes());
    packet[38..41].fill(0);
    packet[41] = 2;
    packet[42] = 8;
    packet[43] = 0x04;
    packet[44] = 1;
    packet[53] = 0xfe;

    let mut rdram = vec![0u8; 64];
    write_logical_bytes(&mut rdram, 0, &packet);
    raw_si_round_trip(&mut rdram);

    assert_eq!(
        crate::copy_save_operations(),
        vec![
            fn64_runtime::SaveOperationEvent {
                at: deadline,
                device: fn64_runtime::SaveType::Eeprom4k,
                operation: fn64_runtime::SaveOperationKind::Write,
                offset: EEPROM_BLOCK_BYTES as u32,
                len: EEPROM_BLOCK_BYTES as u32,
            },
            fn64_runtime::SaveOperationEvent {
                at: deadline,
                device: fn64_runtime::SaveType::ControllerPak,
                operation: fn64_runtime::SaveOperationKind::Read,
                offset: 0,
                len: ACCESSORY_BLOCK_BYTES as u32,
            },
            fn64_runtime::SaveOperationEvent {
                at: deadline,
                device: fn64_runtime::SaveType::Eeprom4k,
                operation: fn64_runtime::SaveOperationKind::Read,
                offset: EEPROM_BLOCK_BYTES as u32,
                len: EEPROM_BLOCK_BYTES as u32,
            },
        ]
    );
}

#[test]
fn raw_eeprom_query_distinguishes_devices_and_reports_no_response() {
    fn query(kind: fn64_runtime::SaveType) -> ([u8; 3], u8) {
        install_eeprom(kind);
        let mut packet = [0u8; 64];
        packet[4] = 1;
        packet[5] = 3;
        packet[6] = 0;
        packet[10] = 0xFE;
        crate::pi::with_pi_dma("raw EEPROM query test", |pi_dma| {
            execute_controller_pif(Cycles::ZERO, &mut packet, pi_dma)
        });
        (packet[7..10].try_into().unwrap(), packet[5])
    }

    assert_eq!(
        query(fn64_runtime::SaveType::Eeprom4k),
        ([0x00, 0x80, 0x00], 3)
    );
    assert_eq!(
        query(fn64_runtime::SaveType::Eeprom16k),
        ([0x00, 0xC0, 0x00], 3)
    );
    assert_eq!(
        query(fn64_runtime::SaveType::SramBanked),
        ([0x00, 0x00, 0x00], 3 | PIF_CHANNEL_NO_RESPONSE)
    );
}

#[test]
fn raw_eeprom_busy_status_rejects_overlap_and_clears_at_deadline() {
    install_eeprom(fn64_runtime::SaveType::Eeprom4k);
    let first = [0x10, 0x21, 0x32, 0x43, 0x54, 0x65, 0x76, 0x87];
    let second = [0xA5; EEPROM_BLOCK_BYTES];

    let write_packet = |payload: [u8; EEPROM_BLOCK_BYTES]| {
        let mut packet = [0u8; 64];
        packet[4] = 10;
        packet[5] = 1;
        packet[6] = 0x05;
        packet[7] = 0xC9;
        packet[8..16].copy_from_slice(&payload);
        packet[17] = 0xFE;
        packet
    };
    let query_packet = || {
        let mut packet = [0u8; 64];
        packet[4] = 1;
        packet[5] = 3;
        packet[6] = 0;
        packet[10] = 0xFE;
        packet
    };

    let start = Cycles::new(50);
    let deadline = start
        .checked_add(fn64_runtime::EEPROM_WRITE_CYCLES)
        .unwrap();
    let mut write = write_packet(first);
    crate::pi::with_pi_dma("raw EEPROM timed write", |pi_dma| {
        execute_controller_pif(start, &mut write, pi_dma)
    });
    assert_eq!(write[16], 0);

    let mut busy_query = query_packet();
    crate::pi::with_pi_dma("raw EEPROM busy query", |pi_dma| {
        execute_controller_pif(start, &mut busy_query, pi_dma)
    });
    assert_eq!(&busy_query[7..10], &[0x00, 0x80, 0x80]);

    let mut read = [0; 64];
    read[4..8].copy_from_slice(&[2, 8, 4, 9]);
    read[16] = 0xfe;
    crate::pi::with_pi_dma("busy EEPROM read", |dma| {
        execute_controller_pif(start, &mut read, dma)
    });
    assert_eq!(read[5], 8 | PIF_CHANNEL_TIMEOUT);

    let mut overlap = write_packet(second);
    crate::pi::with_pi_dma("raw EEPROM overlapping write", |pi_dma| {
        execute_controller_pif(Cycles::new(deadline.get() - 1), &mut overlap, pi_dma)
    });
    assert_eq!(overlap[16], 0x80);

    let mut ready_query = query_packet();
    crate::pi::with_pi_dma("raw EEPROM deadline query", |pi_dma| {
        execute_controller_pif(deadline, &mut ready_query, pi_dma);
        let mut stored = [0; EEPROM_BLOCK_BYTES];
        pi_dma.save_read_into(9 * EEPROM_BLOCK_BYTES, &mut stored);
        assert_eq!(stored, first);
    });
    assert_eq!(&ready_query[7..10], &[0x00, 0x80, 0x00]);
}

#[test]
fn malformed_raw_eeprom_packet_sets_the_timeout_flag_without_touching_the_save() {
    // TX lengths for read and write, RX lengths, and an RTC command to a
    // cartridge whose only Joybus device is an EEPROM.
    for (command, tx, rx) in [
        (0x00, 1, 2),
        (0x04, 1, 8),
        (0x04, 2, 9),
        (0x05, 9, 1),
        (0x05, 11, 1),
        (0x05, 10, 2),
        (0x06, 1, 3),
    ] {
        install_eeprom(fn64_runtime::SaveType::Eeprom4k);
        let mut packet = [0xA5u8; 64];
        packet[..4].fill(0);
        packet[4..7].copy_from_slice(&[tx, rx, command]);
        packet[7] = 0;
        packet[6 + usize::from(tx) + usize::from(rx)] = 0xFE;
        packet[PIF_CONTROLLER_CONTROL] = 0;
        let mut expected = packet;
        expected[5] |= 0x40;
        run_joybus_frame(Cycles::ZERO, &mut packet);
        assert_eq!(packet, expected, "command {command:#04x} tx={tx} rx={rx}");
        crate::pi::with_pi_dma("malformed raw EEPROM test", |pi_dma| {
            assert!(!pi_dma.eeprom_status(Cycles::ZERO).unwrap().busy);
            let mut stored = [0; EEPROM_BLOCK_BYTES];
            pi_dma.save_read_into(0, &mut stored);
            assert_ne!(stored, [0xA5; EEPROM_BLOCK_BYTES]);
        });
    }
}

#[test]
fn public_accessory_crc_vectors_match_rumble_and_block_addresses() {
    assert_eq!(accessory_address_crc(0x0020), 0x15);
    assert_eq!(accessory_address_crc(ACCESSORY_ADDR_RUMBLE_PROBE), 0x01);
    assert_eq!(accessory_address_crc(ACCESSORY_ADDR_RUMBLE_MOTOR), 0x1B);
    assert_eq!(accessory_data_crc(&[0; ACCESSORY_BLOCK_BYTES]), 0x00);
    assert_eq!(accessory_data_crc(&[1; ACCESSORY_BLOCK_BYTES]), 0xEB);
    assert_eq!(accessory_data_crc(&[0x80; ACCESSORY_BLOCK_BYTES]), 0xB8);
}

#[test]
fn raw_rumble_probe_and_write_share_the_high_level_motor_latch() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    load_rom(vec![0; 0x100]);
    set_controller_port_state(0, fn64_runtime::PortState::StandardControllerRumblePak);
    let mut rdram = vec![0u8; 0x200];

    let mut init = ctx_zeroed();
    init.r5 = 0x8000_0100;
    init.r6 = 0;
    unsafe { osMotorInit_recomp(rdram.as_mut_ptr(), &mut init) };
    assert_eq!(init.r2, 0);
    assert!(!rumble_active(0));

    let mut raw_write = vec![0; 39];
    raw_write[0] = 35;
    raw_write[1] = 1;
    raw_write[2] = 0x03;
    raw_write[3..5].copy_from_slice(&0xC01Bu16.to_be_bytes());
    raw_write[5..37].fill(1);
    raw_write[38] = 0xFE;
    write_logical_bytes(&mut rdram, 0, &raw_write);
    raw_si_round_trip(&mut rdram);
    let write_at = Cycles::new(crate::sim_time());
    assert_eq!(read_logical_bytes(&rdram, 37, 1), vec![0xEB]);
    assert!(rumble_active(0));

    let mut stop = ctx_zeroed();
    stop.r4 = 0x8000_0100;
    unsafe { osMotorStop_recomp(rdram.as_mut_ptr(), &mut stop) };
    assert_eq!(stop.r2, 0);
    assert!(!rumble_active(0));

    let mut raw_probe = vec![0; 39];
    raw_probe[0] = 3;
    raw_probe[1] = 33;
    raw_probe[2] = 0x02;
    raw_probe[3..5].copy_from_slice(&0x8001u16.to_be_bytes());
    raw_probe[38] = 0xFE;
    write_logical_bytes(&mut rdram, 0, &raw_probe);
    raw_si_round_trip(&mut rdram);
    assert_eq!(read_logical_bytes(&rdram, 5, 32), vec![0x80; 32]);
    assert_eq!(read_logical_bytes(&rdram, 37, 1), vec![0xB8]);
    assert!(!rumble_active(0), "probe reads must not energize the motor");
    assert_eq!(
        crate::copy_controller_operations(),
        vec![
            fn64_runtime::ControllerOperationEvent {
                at: write_at,
                port: 0,
                device: fn64_runtime::ControllerOperationDevice::RumblePak,
                operation: fn64_runtime::ControllerOperationKind::Control,
            },
            fn64_runtime::ControllerOperationEvent {
                at: write_at,
                port: 0,
                device: fn64_runtime::ControllerOperationDevice::RumblePak,
                operation: fn64_runtime::ControllerOperationKind::Control,
            },
        ]
    );
}

fn padded_channel_one_pak_write() -> [u8; 64] {
    let mut packet = [0; 64];
    packet[..7].copy_from_slice(&[0x00, 0xFF, 0x23, 0x01, 0x03, 0x80, 0x01]);
    packet[7..0x27].fill(0xFE);
    // CRC response slot, struct tail padding, and frame terminator.
    packet[0x27..0x2A].copy_from_slice(&[0xFF, 0x01, 0xFE]);
    packet[PIF_CONTROLLER_CONTROL] = 1;
    packet
}

#[test]
fn raw_pif_rx_format_end_after_absent_controller_pak_write() {
    reset_controller_manager();
    set_controller_port_state(1, fn64_runtime::PortState::Absent);
    let mut rdram = vec![0; 64];
    write_logical_bytes(&mut rdram, 0, &padded_channel_one_pak_write());
    raw_si_round_trip(&mut rdram);

    assert_eq!(read_logical_bytes(&rdram, 0x03, 1), [0x81]);
    assert_eq!(read_logical_bytes(&rdram, 0x27, 3), [0xFF, 0x01, 0xFE]);
    assert_eq!(read_logical_bytes(&rdram, 63, 1), [0]);
}

#[test]
fn raw_pif_rx_format_end_after_present_controller_pak_write() {
    reset_controller_manager();
    set_controller_port_state(1, fn64_runtime::PortState::StandardControllerControllerPak);
    set_controller_pak_bank_count(1, fn64_runtime::ControllerPakBankCount::new(4).unwrap());
    let mut rdram = vec![0; 64];
    write_logical_bytes(&mut rdram, 0, &padded_channel_one_pak_write());
    raw_si_round_trip(&mut rdram);

    assert_eq!(read_logical_bytes(&rdram, 0x03, 1), [0x01]);
    let crc = accessory_data_crc(&[0xFE; ACCESSORY_BLOCK_BYTES]);
    assert_eq!(read_logical_bytes(&rdram, 0x27, 3), [crc, 0x01, 0xFE]);
    assert_eq!(read_logical_bytes(&rdram, 63, 1), [0]);
    with_executor(|executor| assert_eq!(executor.controller_pak(1).unwrap().active_bank(), 2));
}

#[test]
fn raw_pif_dummy_bytes_fill_joybus_block_without_format_end() {
    reset_controller_manager();
    let mut packet = [0xFF; 64];
    packet[PIF_CONTROLLER_CONTROL] = 0x01;
    let mut rdram = vec![0; 64];
    write_logical_bytes(&mut rdram, 0, &packet);
    raw_si_round_trip(&mut rdram);

    packet[PIF_CONTROLLER_CONTROL] = 0;
    assert_eq!(read_logical_bytes(&rdram, 0, 64), packet);
}

#[test]
fn raw_pif_controller_read_fills_joybus_block() {
    use fn64_runtime::{ControllerPort, ControllerPortSet, PortState};

    reset_controller_manager();
    set_controller_port_state(0, PortState::StandardControllerNoPak);
    let mut packet = [0xFF; 64];
    packet[56..59].copy_from_slice(&[0x01, 0x04, 0x01]);
    packet[PIF_CONTROLLER_CONTROL] = 0x01;

    assert_eq!(
        standard_controller_read_ports(&packet, |_| PortState::StandardControllerNoPak),
        ControllerPortSet::from_ports([ControllerPort::PORT_1])
    );
    let mut rdram = vec![0; 64];
    write_logical_bytes(&mut rdram, 0, &packet);
    raw_si_round_trip(&mut rdram);

    packet[59..=PIF_CONTROLLER_CONTROL].fill(0);
    assert_eq!(read_logical_bytes(&rdram, 0, 64), packet);
}

#[test]
fn raw_pif_rx_format_end_at_pif_ram_boundary() {
    reset_controller_manager();
    let mut packet = [0xFF; 64];
    packet[61..63].copy_from_slice(&[0x01, 0xFE]);
    packet[PIF_CONTROLLER_CONTROL] = 0x01;
    let mut rdram = vec![0; 64];
    write_logical_bytes(&mut rdram, 0, &packet);
    raw_si_round_trip(&mut rdram);

    packet[PIF_CONTROLLER_CONTROL] = 0;
    assert_eq!(read_logical_bytes(&rdram, 0, 64), packet);
}

#[test]
fn raw_pif_header_cannot_use_control_byte() {
    reset_controller_manager();
    load_rom(vec![0; 0x100]);
    for cursor in [61, 62] {
        let mut packet = [0xFF; 64];
        packet[cursor..].fill(0x01);
        assert!(standard_controller_read_ports(&packet, |_| {
            panic!("preflight consulted a port for a truncated header")
        })
        .is_empty());
        let mut expected = packet;
        expected[PIF_CONTROLLER_CONTROL] = 0;
        run_joybus_frame(Cycles::ZERO, &mut packet);
        assert_eq!(packet, expected, "header at {cursor}");
    }
}

#[test]
fn raw_pif_response_cannot_use_control_byte() {
    reset_controller_manager();
    load_rom(vec![0; 0x100]);
    set_controller_port_state(0, fn64_runtime::PortState::StandardControllerNoPak);
    let mut packet = [0xFF; 64];
    packet[57..60].copy_from_slice(&[0x01, 0x04, 0x01]);
    packet[PIF_CONTROLLER_CONTROL] = 0x01;

    assert!(standard_controller_read_ports(&packet, |_| {
        fn64_runtime::PortState::StandardControllerNoPak
    })
    .is_empty());
    let mut expected = packet;
    expected[PIF_CONTROLLER_CONTROL] = 0;
    run_joybus_frame(Cycles::ZERO, &mut packet);
    assert_eq!(packet, expected);
}

/// Provenance: n64brew PIF-NUS "Joybus frame" -- a handshake that does not
/// fully fit is ignored, so neither its RX byte nor its flags are written.
#[test]
fn raw_pif_overrun_is_ignored_after_earlier_channels_run() {
    reset_controller_manager();
    load_rom(vec![0; 0x100]);
    set_controller_port_state(0, fn64_runtime::PortState::StandardControllerNoPak);
    set_controller_port_state(1, fn64_runtime::PortState::StandardControllerNoPak);
    set_controller_state(0, 0x4000, 3, 4);
    // The first footprint that no longer fits, the longest one, and RX lengths
    // whose masked value resembles a 0xFE format end.
    for (tx, rx) in [(1, 54), (0x3F, 0x3F), (1, 0x3E), (1, 0x7E)] {
        let mut packet = [0u8; 64];
        packet[..3].copy_from_slice(&[1, 4, 0x01]);
        packet[7..10].copy_from_slice(&[tx, rx, 0x01]);
        packet[PIF_CONTROLLER_CONTROL] = 0x01;
        let mut expected = packet;
        expected[3..7].copy_from_slice(&[0x40, 0x00, 3, 4]);
        expected[PIF_CONTROLLER_CONTROL] = 0;
        assert_eq!(
            standard_controller_read_ports(&packet, |_| {
                fn64_runtime::PortState::StandardControllerNoPak
            }),
            fn64_runtime::ControllerPortSet::from_ports([fn64_runtime::ControllerPort::PORT_1])
        );
        run_joybus_frame(Cycles::ZERO, &mut packet);
        assert_eq!(packet, expected, "tx={tx:#x} rx={rx:#x}");
    }
}

/// Any command bytes at all leave the walker in bounds and terminating.
#[test]
fn arbitrary_joybus_headers_at_every_offset_complete() {
    reset_controller_manager();
    load_rom(vec![0; 0x100]);
    set_controller_port_state(0, fn64_runtime::PortState::StandardControllerNoPak);
    for cursor in 0..PIF_CONTROLLER_CONTROL {
        for tx in 0..=0xFFu8 {
            for rx in [0, 1, 4, 33, 0x3F, 0x7F, 0xFE, 0xFF] {
                let mut packet = [0xFFu8; 64];
                packet[cursor] = tx;
                packet[(cursor + 1).min(62)] = rx;
                packet[(cursor + 2).min(62)] = 0x7E;
                packet[PIF_CONTROLLER_CONTROL] = 0x01;
                run_joybus_frame(Cycles::ZERO, &mut packet);
                assert_eq!(packet[PIF_CONTROLLER_CONTROL], 0);
            }
        }
    }
}

#[test]
fn completed_controller_packet_accepts_pif_rx_format_end() {
    let mut packet = controller_pif_command(ControllerPollKind::Read, 1);
    packet[PIF_CONTROLLER_CONTROL] = 0;
    packet[1] = 0x84;
    packet[7..9].copy_from_slice(&[0x01, 0xFE]);

    assert_eq!(
        completed_controller_channels(&packet, ControllerPollKind::Read),
        [CompletedControllerChannel {
            error: 8,
            response: [0; 4],
        }]
    );
}

#[test]
fn raw_controller_pak_blocks_and_high_level_files_share_data_pages() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    load_rom(vec![0; 0x100]);
    set_controller_port_state(0, fn64_runtime::PortState::StandardControllerControllerPak);
    let key = fn64_runtime::PfsKey {
        company_code: 0x1234,
        game_code: 0x4142_4344,
        game_name: [0x21; 16],
        ext_name: [0x11; 4],
    };
    with_executor(|executor| {
        assert_eq!(
            executor
                .controller_pak_mut(0)
                .expect("configured Controller Pak")
                .allocate(key, fn64_runtime::pfs::PFS_PAGE_SIZE),
            Ok(0)
        );
    });
    let mut rdram = vec![0u8; 0x200];
    let raw_payload = [0x5A; ACCESSORY_BLOCK_BYTES];
    let first_data_address =
        (fn64_runtime::pfs::PFS_MANAGEMENT_PAGES * fn64_runtime::pfs::PFS_PAGE_SIZE) as u16;
    let encoded_address = first_data_address | u16::from(accessory_address_crc(first_data_address));
    let mut raw_write = vec![0; 39];
    raw_write[0] = 35;
    raw_write[1] = 1;
    raw_write[2] = 0x03;
    raw_write[3..5].copy_from_slice(&encoded_address.to_be_bytes());
    raw_write[5..37].copy_from_slice(&raw_payload);
    raw_write[38] = 0xFE;
    write_logical_bytes(&mut rdram, 0, &raw_write);
    raw_si_round_trip(&mut rdram);
    assert_eq!(
        read_logical_bytes(&rdram, 37, 1),
        vec![accessory_data_crc(&raw_payload)]
    );
    with_executor(|executor| {
        let mut semantic = [0; ACCESSORY_BLOCK_BYTES];
        executor
            .controller_pak(0)
            .expect("configured Controller Pak")
            .read(0, 0, &mut semantic)
            .unwrap();
        assert_eq!(semantic, raw_payload);
    });

    let semantic_payload = [0xA5; ACCESSORY_BLOCK_BYTES];
    with_executor(|executor| {
        executor
            .controller_pak_mut(0)
            .expect("configured Controller Pak")
            .write(0, ACCESSORY_BLOCK_BYTES, &semantic_payload)
            .unwrap();
    });
    let second_block = first_data_address + ACCESSORY_BLOCK_BYTES as u16;
    let encoded_second = second_block | u16::from(accessory_address_crc(second_block));
    let mut raw_read = vec![0; 39];
    raw_read[0] = 3;
    raw_read[1] = 33;
    raw_read[2] = 0x02;
    raw_read[3..5].copy_from_slice(&encoded_second.to_be_bytes());
    raw_read[38] = 0xFE;
    write_logical_bytes(&mut rdram, 0, &raw_read);
    let write_at = Cycles::new(crate::sim_time());
    raw_si_round_trip(&mut rdram);
    let read_at = Cycles::new(crate::sim_time());
    assert_eq!(read_logical_bytes(&rdram, 5, 32), semantic_payload);
    assert_eq!(
        read_logical_bytes(&rdram, 37, 1),
        vec![accessory_data_crc(&semantic_payload)]
    );
    assert_eq!(
        crate::copy_save_operations(),
        vec![
            fn64_runtime::SaveOperationEvent {
                at: write_at,
                device: fn64_runtime::SaveType::ControllerPak,
                operation: fn64_runtime::SaveOperationKind::Write,
                offset: u32::from(first_data_address),
                len: ACCESSORY_BLOCK_BYTES as u32,
            },
            fn64_runtime::SaveOperationEvent {
                at: read_at,
                device: fn64_runtime::SaveType::ControllerPak,
                operation: fn64_runtime::SaveOperationKind::Read,
                offset: u32::from(second_block),
                len: ACCESSORY_BLOCK_BYTES as u32,
            },
        ]
    );
}

#[test]
fn raw_controller_pak_bank_select_reaches_high_level_cross_bank_data() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    load_rom(vec![0; 0x100]);
    set_controller_pak_bank_count(0, fn64_runtime::ControllerPakBankCount::new(2).unwrap());
    let key = fn64_runtime::PfsKey {
        company_code: 0x1234,
        game_code: 0x4241_4e4b,
        game_name: [0x22; 16],
        ext_name: [0x12; 4],
    };
    let payload = [0x6c; ACCESSORY_BLOCK_BYTES];
    with_executor(|executor| {
        let pak = executor.controller_pak_mut(0).unwrap();
        let file = pak
            .allocate(key, 122 * fn64_runtime::pfs::PFS_PAGE_SIZE)
            .unwrap();
        pak.write(file, 121 * fn64_runtime::pfs::PFS_PAGE_SIZE, &payload)
            .unwrap();
    });

    let encoded_select = ACCESSORY_ADDR_RUMBLE_PROBE | u16::from(accessory_address_crc(0x8000));
    let mut select = [0u8; 64];
    select[0] = 35;
    select[1] = 1;
    select[2] = 0x03;
    select[3..5].copy_from_slice(&encoded_select.to_be_bytes());
    select[5..37].fill(1);
    select[38] = 0xfe;
    let select_operations = crate::pi::with_pi_dma("raw Controller Pak bank select", |pi_dma| {
        execute_controller_pif(Cycles::ZERO, &mut select, pi_dma)
    });
    assert!(select_operations.save_operations.is_empty());
    assert!(select_operations.controller_operations.is_empty());
    assert_eq!(select[37], accessory_data_crc(&[1; ACCESSORY_BLOCK_BYTES]));

    let address = fn64_runtime::pfs::PFS_PAGE_SIZE as u16;
    let encoded = address | u16::from(accessory_address_crc(address));
    let mut read = [0u8; 64];
    read[0] = 3;
    read[1] = 33;
    read[2] = 0x02;
    read[3..5].copy_from_slice(&encoded.to_be_bytes());
    read[38] = 0xfe;
    let read_operations = crate::pi::with_pi_dma("raw Controller Pak banked read", |pi_dma| {
        execute_controller_pif(Cycles::ZERO, &mut read, pi_dma)
    });
    assert_eq!(&read[5..37], &payload);
    assert_eq!(read[37], accessory_data_crc(&payload));
    with_executor(|executor| {
        assert_eq!(executor.controller_pak(0).unwrap().active_bank(), 1);
    });
    assert_eq!(
        read_operations.save_operations,
        vec![fn64_runtime::SaveOperationEvent {
            at: Cycles::ZERO,
            device: fn64_runtime::SaveType::ControllerPak,
            operation: fn64_runtime::SaveOperationKind::Read,
            offset: (fn64_runtime::pfs::PFS_BANK_CAPACITY + fn64_runtime::pfs::PFS_PAGE_SIZE)
                as u32,
            len: ACCESSORY_BLOCK_BYTES as u32,
        }]
    );
    assert!(read_operations.controller_operations.is_empty());
}

#[test]
fn raw_transfer_pak_reaches_banked_game_boy_rom_and_persistent_ram() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    load_rom(vec![0; 0x100]);
    set_controller_port_state(0, fn64_runtime::PortState::StandardControllerTransferPak);
    let mut gb_rom = vec![0xff; 64 * 0x4000];
    gb_rom[0x147] = 0x03; // MBC1 + RAM + battery
    gb_rom[0x149] = 0x03; // 32 KiB RAM
    for bank in 0..64 {
        gb_rom[bank * 0x4000] = bank as u8;
    }
    insert_transfer_pak_cartridge(0, gb_rom, None).unwrap();

    let write = |address: u16, value: u8| {
        let encoded = address | u16::from(accessory_address_crc(address));
        let mut packet = [0u8; 64];
        packet[0] = 35;
        packet[1] = 1;
        packet[2] = 0x03;
        packet[3..5].copy_from_slice(&encoded.to_be_bytes());
        packet[5..37].fill(value);
        packet[38] = 0xfe;
        crate::pi::with_pi_dma("raw Transfer Pak write", |pi_dma| {
            execute_controller_pif(Cycles::ZERO, &mut packet, pi_dma)
        });
        assert_eq!(packet[37], accessory_data_crc(&[value; 32]));
    };
    let read = |address: u16| {
        let encoded = address | u16::from(accessory_address_crc(address));
        let mut packet = [0u8; 64];
        packet[0] = 3;
        packet[1] = 33;
        packet[2] = 0x02;
        packet[3..5].copy_from_slice(&encoded.to_be_bytes());
        packet[38] = 0xfe;
        crate::pi::with_pi_dma("raw Transfer Pak read", |pi_dma| {
            execute_controller_pif(Cycles::ZERO, &mut packet, pi_dma)
        });
        let data: [u8; 32] = packet[5..37].try_into().unwrap();
        assert_eq!(packet[37], accessory_data_crc(&data));
        data
    };

    assert_eq!(read(0x8000), [0; 32]);
    write(0x8000, 0x84);
    assert_eq!(read(0x8000), [0x84; 32]);
    assert_eq!(read(0xb000), [0x84; 32]);

    // Transfer bank zero exposes GB 0x2000 at accessory 0xe000; select
    // MBC1 ROM bank two, then Transfer bank one exposes GB 0x4000.
    write(0xe000, 2);
    write(0xa000, 1);
    assert_eq!(read(0xc000)[0], 2);

    // Select MBC1 RAM banking mode and RAM bank two, then write GB
    // 0xa000 through Transfer bank two. The host-visible cartridge RAM
    // must observe the same byte, proving raw Joybus and persistence use
    // one backing store.
    write(0xa000, 0);
    write(0xc000, 0x0a);
    write(0xa000, 1);
    write(0xc000, 2);
    write(0xe000, 1);
    write(0xa000, 2);
    write(0xe000, 0x5a);
    assert_eq!(read(0xe000), [0x5a; 32]);
    with_executor(|executor| {
        assert_eq!(
            executor
                .transfer_pak(0)
                .expect("configured Transfer Pak")
                .cartridge_ram()
                .expect("MBC1 cartridge RAM")[2 * 0x2000],
            0x5a
        );
    });
}

#[test]
fn raw_and_high_level_transfer_pak_paths_share_one_mbc3_guest_clock() {
    fn high_transfer(rdram: &mut [u8], write: bool, address: u16, buffer_offset: u32) {
        let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram.as_mut_ptr()) };
        let mut ctx = ctx_zeroed();
        ctx.r4 = 0x8000_0200;
        ctx.r5 = u64::from(write);
        ctx.r6 = u64::from(address);
        ctx.r7 = u64::from(0x8000_0000 | buffer_offset);
        ctx.r29 = 0x8000_0080;
        unsafe { storage.write_u32(RdramAddr::from_offset(0x90), 32) };
        unsafe { crate::gbpak::osGbpakReadWrite_recomp(rdram.as_mut_ptr(), &mut ctx) };
        assert_eq!(ctx.r2, 0);
    }

    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    load_rom(vec![0; 0x100]);
    set_controller_port_state(0, fn64_runtime::PortState::StandardControllerTransferPak);
    let mut gb_rom = vec![0xff; 4 * 0x4000];
    gb_rom[0x147] = 0x10; // MBC3 + timer + RAM + battery
    gb_rom[0x149] = 0x03; // 32 KiB RAM
    insert_transfer_pak_cartridge(0, gb_rom, None).unwrap();

    let raw_write = |address: u16, value: u8, now: Cycles| {
        let encoded = address | u16::from(accessory_address_crc(address));
        let mut packet = [0u8; 64];
        packet[0] = 35;
        packet[1] = 1;
        packet[2] = 0x03;
        packet[3..5].copy_from_slice(&encoded.to_be_bytes());
        packet[5..37].fill(value);
        packet[38] = 0xfe;
        crate::pi::with_pi_dma("raw timed Transfer Pak write", |pi_dma| {
            execute_controller_pif(now, &mut packet, pi_dma)
        });
        assert_eq!(packet[37], accessory_data_crc(&[value; 32]));
    };
    let raw_read = |address: u16, now: Cycles| {
        let encoded = address | u16::from(accessory_address_crc(address));
        let mut packet = [0u8; 64];
        packet[0] = 3;
        packet[1] = 33;
        packet[2] = 0x02;
        packet[3..5].copy_from_slice(&encoded.to_be_bytes());
        packet[38] = 0xfe;
        crate::pi::with_pi_dma("raw timed Transfer Pak read", |pi_dma| {
            execute_controller_pif(now, &mut packet, pi_dma)
        });
        let data: [u8; 32] = packet[5..37].try_into().unwrap();
        assert_eq!(packet[37], accessory_data_crc(&data));
        data
    };

    // Raw Joybus powers the Pak, enables MBC3 RAM/RTC, halts the timer,
    // initializes seconds to zero, then resumes it at guest cycle zero.
    raw_write(0x8000, 0x84, Cycles::ZERO);
    raw_write(0xa000, 0, Cycles::ZERO);
    raw_write(0xc000, 0x0a, Cycles::ZERO);
    raw_write(0xa000, 1, Cycles::ZERO);
    raw_write(0xc000, 0x0c, Cycles::ZERO);
    raw_write(0xa000, 2, Cycles::ZERO);
    raw_write(0xe000, 0x40, Cycles::ZERO);
    raw_write(0xa000, 1, Cycles::ZERO);
    raw_write(0xc000, 0x08, Cycles::ZERO);
    raw_write(0xa000, 2, Cycles::ZERO);
    raw_write(0xe000, 0, Cycles::ZERO);
    raw_write(0xa000, 1, Cycles::ZERO);
    raw_write(0xc000, 0x0c, Cycles::ZERO);
    raw_write(0xa000, 2, Cycles::ZERO);
    raw_write(0xe000, 0, Cycles::ZERO);

    let mut rdram = vec![0; 0x800];
    let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram.as_mut_ptr()) };
    unsafe {
        storage.write_u32(RdramAddr::from_offset(0x200), 0x10);
        storage.write_u32(RdramAddr::from_offset(0x208), 0);
        for offset in 0..32 {
            storage.write_u8(RdramAddr::from_offset(0x300 + offset), 0);
            storage.write_u8(RdramAddr::from_offset(0x340 + offset), 1);
            storage.write_u8(RdramAddr::from_offset(0x380 + offset), 0x08);
        }
    }

    crate::advance_virtual_time(fn64_runtime::CPU_CLOCK_HZ - 1);
    high_transfer(&mut rdram, true, 0x6000, 0x300);
    high_transfer(&mut rdram, true, 0x6000, 0x340);
    high_transfer(&mut rdram, true, 0x4000, 0x380);
    high_transfer(&mut rdram, false, 0xa000, 0x400);
    assert_eq!(unsafe { storage.read_u8(RdramAddr::from_offset(0x400)) }, 0);

    crate::advance_virtual_time(fn64_runtime::CPU_CLOCK_HZ);
    high_transfer(&mut rdram, false, 0xa000, 0x440);
    assert_eq!(
        unsafe { storage.read_u8(RdramAddr::from_offset(0x440)) },
        0,
        "high-level read must retain the prior RTC latch"
    );
    high_transfer(&mut rdram, true, 0x6000, 0x300);
    high_transfer(&mut rdram, true, 0x6000, 0x340);
    high_transfer(&mut rdram, false, 0xa000, 0x480);
    assert_eq!(unsafe { storage.read_u8(RdramAddr::from_offset(0x480)) }, 1);
    assert_eq!(
        raw_read(0xe000, Cycles::new(fn64_runtime::CPU_CLOCK_HZ)),
        [1; 32]
    );
}

#[test]
fn host_battery_forwarding_materializes_before_guest_access() {
    let mut gb_rom = vec![0xff; 4 * 0x4000];
    gb_rom[0x147] = 0x10;
    gb_rom[0x149] = 0x03;
    let mut source = fn64_runtime::TransferPak::new();
    source.insert_cartridge(gb_rom.clone(), None).unwrap();
    let metadata = source
        .checkpoint_mbc3_battery(
            Cycles::new(fn64_runtime::CPU_CLOCK_HZ / 2),
            fn64_runtime::HostUnixNanos::new(1_000_000_000),
        )
        .unwrap()
        .unwrap();

    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    load_rom(vec![0; 0x100]);
    set_controller_port_state(0, fn64_runtime::PortState::StandardControllerTransferPak);
    insert_transfer_pak_cartridge_with_battery(
        0,
        gb_rom,
        None,
        Some(fn64_runtime::Mbc3BatteryRestore::new(
            metadata,
            fn64_runtime::HostUnixNanos::new(2_500_000_000),
        )),
    )
    .unwrap();
    let checkpoint =
        checkpoint_transfer_pak_battery(0, fn64_runtime::HostUnixNanos::new(3_000_000_000))
            .unwrap()
            .unwrap();
    assert_eq!(checkpoint.rtc()[0], 2);
    assert_eq!(checkpoint.subsecond_cycles(), 0);
}

#[test]
fn hw2c_transfer_pak_removal_changes_status_and_disconnects_data() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    load_rom(vec![0; 0x100]);
    set_controller_port_state(0, fn64_runtime::PortState::StandardControllerTransferPak);
    let mut gb_rom = vec![0xff; 2 * 0x4000];
    gb_rom[0x147] = 0x00;
    gb_rom[0x149] = 0;
    insert_transfer_pak_cartridge(0, gb_rom, None).unwrap();
    with_executor(|executor| {
        let pak = executor.transfer_pak_mut(0).unwrap();
        pak.write_block(0x8000, &[0x84; 32]);
        assert!(pak.remove_cartridge().is_some());
        let mut status = [0xff; 32];
        pak.read_block(0xb000, &mut status);
        assert_eq!(status, [0xc0; 32]);
        pak.write_block(0xc000, &[0x11; 32]);
        pak.read_block(0xc000, &mut status);
        assert_eq!(status, [0; 32]);
    });
}

#[test]
fn malformed_raw_accessory_address_crc_returns_inverted_zero_crc() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    load_rom(vec![0; 0x100]);
    set_controller_port_state(0, fn64_runtime::PortState::StandardControllerRumblePak);
    let mut packet = [0u8; 64];
    packet[0] = 3;
    packet[1] = 33;
    packet[2] = 0x02;
    packet[3..5].copy_from_slice(&0xC000u16.to_be_bytes());
    packet[38] = 0xFE;
    packet[5..38].fill(0xaa);
    crate::pi::with_pi_dma("malformed raw accessory test", |pi_dma| {
        execute_controller_pif(Cycles::ZERO, &mut packet, pi_dma)
    });
    assert_eq!(packet[5..37], [0; 32]);
    assert_eq!(packet[37], 0xff);
}

/// osContInit: (1) OSContStatus entries must be written SWIZZLED (^3) like
/// osContGetQuery, and (2) ctlBitfield is a `u8*` -- a SINGLE swizzled
/// byte, no +1 store. Fails against the bug (flat status stores + two
/// bitfield bytes at flat +0/+1).
#[test]
fn os_cont_init_swizzles_status_and_writes_single_bitfield_byte() {
    reset_controller_manager();
    // data at offset 0x40 (16 bytes = 4 OSContStatus), bitfield at 0x80.
    let mut rdram = vec![0xEEu8; 256].leak(); // 0xEE sentinel: catch stray writes.
    assert_eq!(
        run_controller_init(&mut rdram, 0x8000_0008, 0x8000_0080, 0x8000_0040, 351,),
        0
    );

    // Port 0 is a standard controller (type 0x0005). The swizzled entry
    // [type_hi=0x00, type_lo=0x05, status=0x00, pad=0x00] lands at
    // (0x40+o)^3, so logical byte 1 (0x05) is at host 0x40+ (1^3)=0x40+2.
    let logical = |base: usize, o: usize| rdram[(base + o) ^ 3];
    assert_eq!(logical(0x40, 0), 0x00, "port0 type_hi");
    assert_eq!(logical(0x40, 1), 0x05, "port0 type_lo (CONT_TYPE_STANDARD)");
    assert_eq!(logical(0x40, 2), 0x00, "port0 status");
    assert_eq!(logical(0x40, 3), 0x00, "port0 pad");
    // Port 1 absent -> [0,0,0,CONT_NO_RESPONSE_ERROR] swizzled.
    assert_eq!(logical(0x44, 3), CONT_NO_RESPONSE_ERROR, "port1 errno");

    // ctlBitfield: a SINGLE swizzled byte = mask (0x01, only port 0). The
    // flat address 0x80 must stay the 0xEE sentinel (the buggy flat store
    // would overwrite it), and 0x81 must stay 0xEE (the buggy +1 store
    // would clobber this adjacent byte).
    assert_eq!(
        rdram[0x80 ^ 3],
        0x01,
        "bitfield: single swizzled byte, port0 set"
    );
    assert_eq!(
        rdram[0x80], 0xEE,
        "flat bitfield addr untouched (no flat store)"
    );
    assert_eq!(rdram[0x81], 0xEE, "adjacent byte untouched (no +1 store)");
}

#[test]
fn motor_init_start_and_stop_share_the_configured_accessory_state() {
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    set_controller_port_state(0, fn64_runtime::PortState::StandardControllerRumblePak);

    let mut rdram = vec![0u8; 0x100];
    let pfs_vram = 0x8000_0040u64;
    let queue_vram = 0x8000_0080u64;
    let mut init = ctx_with(queue_vram, pfs_vram, 0);
    unsafe { osMotorInit_recomp(rdram.as_mut_ptr(), &mut init) };
    assert_eq!(init.r2, 0);
    assert_eq!(u32::from_ne_bytes(rdram[0x40..0x44].try_into().unwrap()), 8);
    assert_eq!(
        u32::from_ne_bytes(rdram[0x44..0x48].try_into().unwrap()),
        queue_vram as u32
    );
    assert_eq!(u32::from_ne_bytes(rdram[0x48..0x4c].try_into().unwrap()), 0);
    assert_eq!(
        with_executor(|exec| exec.pif().query_response(0)),
        [0x05, 0x00, fn64_runtime::CONT_CARD_ON]
    );

    let mut access = ctx_zeroed();
    access.r4 = pfs_vram;
    unsafe { osMotorStart_recomp(rdram.as_mut_ptr(), &mut access) };
    assert_eq!(access.r2, 0);
    assert!(rumble_active(0));

    unsafe { osMotorStop_recomp(rdram.as_mut_ptr(), &mut access) };
    assert_eq!(access.r2, 0);
    assert!(!rumble_active(0));
}

#[test]
fn motor_init_returns_documented_no_pak_and_wrong_device_errors() {
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    let mut rdram = vec![0u8; 0x100];
    let mut ctx = ctx_with(0x8000_0080, 0x8000_0040, 0);

    unsafe { osMotorInit_recomp(rdram.as_mut_ptr(), &mut ctx) };
    assert_eq!(ctx.r2, PFS_ERR_NOPACK as u64);

    set_controller_port_state(0, fn64_runtime::PortState::StandardControllerControllerPak);
    unsafe { osMotorInit_recomp(rdram.as_mut_ptr(), &mut ctx) };
    assert_eq!(ctx.r2, PFS_ERR_DEVICE as u64);
}

#[test]
fn controller_dma_completion_raises_the_shared_mi_si_source() {
    reset_controller_manager();
    initialize_controller_manager_for_test(4);
    crate::pi::set_mi_interrupt_mask(fn64_runtime::InterruptSource::Si.bit());
    let queue = RdramAddr::from_offset(0x40);
    with_executor(|exec| {
        exec.create_mesg_queue(queue, 1);
        exec.set_event_mesg(OS_EVENT_SI, queue, 0);
    });
    let mut ctx = ctx_zeroed();
    ctx.r4 = queue.to_kseg0() as u64;
    unsafe { osContStartQuery_recomp(std::ptr::null_mut(), &mut ctx) };

    let before = crate::pi::read_live_device_mmio(0xFFFF_FFFF_A430_0008).unwrap();
    assert_eq!(before & fn64_runtime::InterruptSource::Si.bit(), 0);
    assert_eq!(
        with_executor(|exec| exec.recv_mesg(99, queue, false)),
        fn64_runtime::RecvMesgOutcome::WouldBlock
    );
    crate::advance_virtual_time(crate::next_device_deadline().unwrap());

    let pending = crate::pi::read_live_device_mmio(0xFFFF_FFFF_A430_0008).unwrap();
    assert_ne!(pending & fn64_runtime::InterruptSource::Si.bit(), 0);
    assert!(crate::pi::cpu_interrupt_pending());
    assert_eq!(
        with_executor(|exec| exec.recv_mesg(99, queue, false)),
        fn64_runtime::RecvMesgOutcome::Delivered(0)
    );
}

#[test]
fn pif_skip_byte_0x80_advances_channel_without_consuming_rx_length() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    load_rom(vec![0; 0x100]);
    set_controller_port_state(0, fn64_runtime::PortState::StandardControllerRumblePak);
    set_controller_port_state(2, fn64_runtime::PortState::StandardControllerNoPak);

    // Case 1: 0x80 immediately before 0xFE (World Tour Rumble Pak probe shape).
    let mut packet = [0u8; 64];
    packet[0] = 0xFF;
    packet[1] = 0x01;
    packet[2] = 0x03;
    packet[3] = 0x00;
    packet[7] = 0x80;
    packet[8] = 0xFE;
    crate::pi::with_pi_dma("pif 0x80 trailing skip test", |pi_dma| {
        execute_controller_pif(Cycles::ZERO, &mut packet, pi_dma)
    });
    assert_eq!(&packet[4..7], &[0x05, 0x00, 0x01]);

    // Case 2: 0x80 mid-frame advances port without consuming the next byte as rx_size.
    let mut packet2 = [0u8; 64];
    packet2[0] = 0x80; // skip port 0
    packet2[1] = 0x80; // skip port 1
    packet2[2] = 0x01; // query port 2
    packet2[3] = 0x03;
    packet2[4] = 0x00;
    packet2[8] = 0xFE;
    crate::pi::with_pi_dma("pif 0x80 mid-frame skip test", |pi_dma| {
        execute_controller_pif(Cycles::ZERO, &mut packet2, pi_dma)
    });
    assert_eq!(&packet2[5..8], &[0x05, 0x00, 0x00]);
}

#[test]
fn pif_control_0x02_executes_cic_nus_6105_challenge_response_without_joybus_walk() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    load_rom(vec![0; 0x100]);
    let mut packet = [0xFFu8; 64];
    packet[0x2e] = 0x0F;
    packet[0x2f] = 0x0F;
    let challenge: [u8; 15] = [
        0x00, 0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66,
    ];
    packet[0x30..0x3f].copy_from_slice(&challenge);
    packet[PIF_CONTROLLER_CONTROL] = PIF_CONTROL_CIC6105_CHALLENGE;

    assert!(
        standard_controller_read_ports(&packet, |_| {
            fn64_runtime::PortState::StandardControllerNoPak
        })
        .is_empty(),
        "PIF command 0x02 must not request live controller input"
    );

    // Full 15-byte expected response derived independently from the public
    // N64brew / ISC ares CIC-NUS-6105 lut0/lut1 nibble state machine; this
    // vector exercises LUT0, LUT1, the (1|9 -> LUT1) override, and the
    // (B|E -> LUT0) override across all 30 nibbles.
    const EXPECTED: [u8; 15] = [
        0xBF, 0xE0, 0x3B, 0xE4, 0x1F, 0x60, 0xB1, 0x82, 0x55, 0xAD, 0xDD, 0x29, 0xD7, 0xA1, 0x53,
    ];
    const EXPECTED_ZERO: [u8; 15] = [
        0xBF, 0x9F, 0x9F, 0x9F, 0x9F, 0x9F, 0x9F, 0x9F, 0x9F, 0x9F, 0x9F, 0x9F, 0x9F, 0x9F, 0x9F,
    ];
    assert_eq!(cic_nus_6105_challenge_response(&[0u8; 15]), EXPECTED_ZERO);

    crate::pi::with_pi_dma("pif cic6105 challenge test", |pi_dma| {
        execute_controller_pif(Cycles::ZERO, &mut packet, pi_dma)
    });
    assert_eq!(&packet[..0x2e], &[0xFFu8; 0x2e]);
    assert_eq!(&packet[0x2e..0x30], &[0x00, 0x00]);
    assert_eq!(&packet[0x30..0x3f], &EXPECTED);
    assert_eq!(packet[PIF_CONTROLLER_CONTROL], 0);
}

fn raw_si_dma(rdram: &mut [u8], direction: u64) {
    let mut dma = ctx_zeroed();
    dma.r4 = direction;
    dma.r5 = 0x8000_0000;
    unsafe { __osSiRawStartDma_recomp(rdram.as_mut_ptr(), &mut dma) };
    assert_eq!(dma.r2, 0);
    crate::advance_virtual_time(crate::next_device_deadline().unwrap());
}

fn cic_challenge_packet(control: u8) -> [u8; 64] {
    let mut packet = [0u8; 64];
    packet[0x30..0x3f].copy_from_slice(&[
        0x00, 0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66,
    ]);
    packet[PIF_CONTROLLER_CONTROL] = control;
    packet
}

/// A challenge write drops an earlier Joybus parse: fn64 re-walks PIF RAM,
/// and the challenge response is not a frame. The first read answers the
/// challenge; a second read copies the response again instead of walking it
/// as Joybus commands, even though a read-buttons frame was parsed before.
#[test]
fn raw_cic_challenge_response_survives_a_second_read_dma() {
    reset_controller_manager();
    load_rom(vec![0; 0x100]);
    set_controller_port_state(0, fn64_runtime::PortState::StandardControllerNoPak);
    let mut rdram = vec![0u8; 64];
    write_logical_bytes(&mut rdram, 0, &controller_pif_command(ControllerPollKind::Read, 1));
    raw_si_round_trip(&mut rdram);
    assert!(
        with_host(|host| host.device_fabric.evidence_snapshot().joybus_frame_configured),
        "the read-buttons frame was parsed first"
    );

    write_logical_bytes(&mut rdram, 0, &cic_challenge_packet(PIF_CONTROL_CIC6105_CHALLENGE));
    raw_si_dma(&mut rdram, 1);
    raw_si_dma(&mut rdram, 0);
    let response = read_logical_bytes(&rdram, 0, 64);
    assert_eq!(response[0x30..0x32], [0xBF, 0xE0]);
    assert_eq!(response[63], 0);

    write_logical_bytes(&mut rdram, 0, &[0x5A; 64]);
    raw_si_dma(&mut rdram, 0);
    assert_eq!(read_logical_bytes(&rdram, 0, 64), response);
}

#[test]
fn hw2b_raw_combined_challenge() {
    reset_controller_manager();
    load_rom(vec![0; 0x100]);
    let mut rdram = vec![0u8; 64];
    write_logical_bytes(&mut rdram, 0, &cic_challenge_packet(0x03));
    raw_si_dma(&mut rdram, 1);
    assert_eq!(
        with_host(|host| host.device_fabric.pif_ram()[63]),
        0x03,
        "the write keeps both command bits"
    );
    raw_si_dma(&mut rdram, 0);
    let response = read_logical_bytes(&rdram, 0, 64);
    assert_eq!(response[0x30..0x32], [0xbf, 0xe0]);
    assert_eq!(response[63], 0);
}

#[test]
fn hw2c_dma_masks_boot_and_reserved_bits() {
    load_rom(vec![0; 0x100]);
    for control in [0x98u8, 0x08, 0x10, 0x20, 0x40, 0x09, 0xff] {
        reset_controller_manager();
        let mut rdram = vec![0u8; 64];
        write_logical_bytes(&mut rdram, 63, &[control]);
        raw_si_dma(&mut rdram, 1);
        let expected = if control & 2 == 0 {0} else {control & 3};
        assert_eq!(with_host(|host| host.device_fabric.pif_ram()[63]), expected);
    }
}

#[test]
fn raw_dma_write_admits_terminate_boot_0x08_and_0x09() {
    for control in [0x08u8, 0x09] {
        reset_controller_manager();
        load_rom(vec![0; 0x100]);
        let mut rdram = vec![0u8; 64];
        rdram[0..4].copy_from_slice(&[0xFF, 0x01, 0x04, 0x01]);
        rdram[8] = 0xFE;
        write_logical_bytes(&mut rdram, 63, &[control]);
        raw_si_dma(&mut rdram, 1);
        assert_eq!(
            with_host(|host| host.device_fabric.pif_ram()[63]),
            0,
            "control byte {control:#04x} clears 0x08 (and 0x01 when set)"
        );
    }
}

#[test]
fn pif_control_0x01_with_cic6105_like_payload_is_an_ignored_joybus_overrun() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    load_rom(vec![0; 0x100]);
    let mut packet = [0xFFu8; 64];
    packet[0x2e] = 0x0F;
    packet[0x2f] = 0x0F;
    packet[PIF_CONTROLLER_CONTROL] = 0x01;
    let mut expected = packet;
    expected[PIF_CONTROLLER_CONTROL] = 0;
    run_joybus_frame(Cycles::ZERO, &mut packet);
    assert_eq!(packet, expected);
}

#[test]
fn pif_tx_skip_and_reset_flags_consume_full_footprint_and_respect_five_channel_limit() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    load_rom(vec![0; 0x100]);
    set_controller_port_state(0, fn64_runtime::PortState::StandardControllerNoPak);
    set_controller_port_state(1, fn64_runtime::PortState::StandardControllerNoPak);
    set_controller_state(0, 0xAAAA, 10, 20);
    set_controller_state(1, 0x5555, -15, 25);

    // For each flagged TX byte on channel 0 (`0x81` skip, `0x41` reset, `0xC1`
    // skip overriding reset), channel 0 must consume its full 7-byte footprint
    // without touching RX bytes or requesting live input on port 0, while
    // channel 1 executes normally and reads port 1's state.
    for flagged_tx in [0x81u8, 0x41u8, 0xC1u8] {
        let mut packet = [0u8; 64];
        packet[0..7].copy_from_slice(&[flagged_tx, 0x04, 0x01, 0xDE, 0xAD, 0xBE, 0xEF]);
        packet[7..14].copy_from_slice(&[0x01, 0x04, 0x01, 0, 0, 0, 0]);
        packet[14] = 0xFE;

        let reads = standard_controller_read_ports(&packet, |port| {
            with_executor(|exec| exec.pif().port_state(port))
        });
        assert_eq!(
            reads,
            fn64_runtime::ControllerPortSet::from_ports([fn64_runtime::ControllerPort::PORT_2]),
            "flagged_tx={flagged_tx:#04x} must skip port 0 read admission and admit port 1"
        );

        crate::pi::with_pi_dma("pif tx flag test", |pi_dma| {
            execute_controller_pif(Cycles::ZERO, &mut packet, pi_dma)
        });
        assert_eq!(
            &packet[3..7],
            &[0xDE, 0xAD, 0xBE, 0xEF],
            "flagged_tx={flagged_tx:#04x} must leave channel 0 RX bytes untouched"
        );
        assert_eq!(
            &packet[10..14],
            &[0x55, 0x55, (-15i8) as u8, 25u8],
            "flagged_tx={flagged_tx:#04x} must advance cleanly to channel 1"
        );
    }

    // Five skipped channels exhaust all 5 hardware slots; trailing unmodeled
    // bytes after channel 5 are ignored by both preflight and execution.
    let mut five_then_garbage = [0xFDu8; 64];
    five_then_garbage[0..5].copy_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00]);
    five_then_garbage[5..12].copy_from_slice(&[0x01, 0x04, 0x99, 0, 0, 0, 0]);
    five_then_garbage[63] = 0;
    assert!(
        standard_controller_read_ports(&five_then_garbage, |port| {
            with_executor(|exec| exec.pif().port_state(port))
        })
        .is_empty()
    );
    crate::pi::with_pi_dma("pif 5-channel limit test", |pi_dma| {
        execute_controller_pif(Cycles::ZERO, &mut five_then_garbage, pi_dma)
    });
}

#[test]
fn raw_mmio_dram_to_pif_stages_source_at_admission_for_live_controller_read() {
    reset_controller_manager();
    set_controller_port_state(0, fn64_runtime::PortState::StandardControllerNoPak);
    set_controller_state(0, 0x8000, 11, -12);

    let mut rdram = vec![0u8; 0x200];
    let mut frame = [0u8; 64];
    frame[0..8].copy_from_slice(&[0xFF, 0x01, 0x04, 0x01, 0xFF, 0xFF, 0xFF, 0xFF]);
    frame[8] = 0xFE;
    frame[63] = 0x01;
    {
        let mut view = fn64_runtime::RdramViewMut::from_storage(&mut rdram);
        for (i, byte) in frame.iter().copied().enumerate() {
            view.write_u8(RdramAddr::from_offset(0x40 + i as u32), byte);
        }
    }

    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });

    // Admit raw MMIO WR64B from 0x40 -> PIF RAM.
    assert!(crate::pi::write_live_device_mmio(0xFFFF_FFFF_A480_0000, 0x40));
    assert!(crate::pi::write_live_device_mmio(
        0xFFFF_FFFF_A480_0010,
        0x1FC0_07C0
    ));
    let wr_done = crate::next_device_deadline().expect("WR64B completion deadline");

    // Overwrite 0x40..0x80 with the 17-word all-skip clear while WR64B is in flight
    // and verify SI reports busy (and rejects an overlapping RD64B without losing WR64B).
    {
        let mut view = fn64_runtime::RdramViewMut::from_storage(&mut rdram);
        for word_idx in 0..15u32 {
            view.write_u32(RdramAddr::from_offset(0x40 + word_idx * 4), 0x0000_00FF);
        }
        view.write_u32(RdramAddr::from_offset(0x7C), 0x0000_0000);
    }
    assert_eq!(
        crate::pi::read_live_device_mmio(0xFFFF_FFFF_A480_0018).unwrap() & 1,
        1
    );
    assert!(crate::pi::write_live_device_mmio(
        0xFFFF_FFFF_A480_0004,
        0x1FC0_07C0
    ));

    // Advance to WR64B completion and acknowledge SI interrupt.
    crate::advance_virtual_time(wr_done);
    assert!(crate::pi::write_live_device_mmio(0xFFFF_FFFF_A480_0018, 0));

    // Issue raw MMIO RD64B back into 0x40 and verify port 1's live controller read executed.
    assert!(crate::pi::write_live_device_mmio(0xFFFF_FFFF_A480_0000, 0x40));
    assert!(crate::pi::write_live_device_mmio(
        0xFFFF_FFFF_A480_0004,
        0x1FC0_07C0
    ));
    let rd_done = crate::next_device_deadline().expect("RD64B completion deadline");
    crate::advance_virtual_time(rd_done);

    let view = fn64_runtime::RdramView::from_storage(&rdram);
    assert_eq!(view.read_u8(RdramAddr::from_offset(0x44)), 0x80);
    assert_eq!(view.read_u8(RdramAddr::from_offset(0x45)), 0x00);
    assert_eq!(view.read_u8(RdramAddr::from_offset(0x46)) as i8, 11);
    assert_eq!(view.read_u8(RdramAddr::from_offset(0x47)) as i8, -12);
    assert!(
        crate::copy_controller_operations().iter().any(|op| {
            op.port == 0
                && op.device == fn64_runtime::ControllerOperationDevice::StandardController
                && op.operation == fn64_runtime::ControllerOperationKind::Read
        }),
        "staged WR64B must preserve the 0x01 command so RD64B records a standard controller read"
    );

    with_host(|host| {
        host.runtime_rdram = std::ptr::null_mut();
        host.runtime_rdram_len = 0;
    });
}

#[test]
fn hw2b_accessory_probes() {
    reset_controller_manager();
    load_rom(vec![0; 0x100]);
    let transfer = |address: u16, write: Option<u8>, corrupt: bool| {
        let mut p = [0; 64];
        p[..3].copy_from_slice(if write.is_some() {
            &[35, 1, 3]
        } else {
            &[3, 33, 2]
        });
        p[3..5].copy_from_slice(
            &(address | u16::from(accessory_address_crc(address)) ^ u16::from(corrupt))
                .to_be_bytes(),
        );
        if let Some(value) = write {
            p[5..37].fill(value);
            if value == 0x42 {
                p[6] = 1;
            }
        }
        p[38] = 0xfe;
        crate::pi::with_pi_dma("probe", |dma| {
            execute_controller_pif(Cycles::ZERO, &mut p, dma)
        });
        p
    };
    set_controller_port_state(0, fn64_runtime::PortState::StandardControllerControllerPak);
    let original = with_executor(|e| e.controller_pak(0).unwrap().raw_image().to_vec());
    for addr in [0x8000, 0xffe0] {
        let p = transfer(addr, Some(0x42), false);
        assert_eq!(p[37], joybus_data_crc(&p[5..37]));
    }
    assert_eq!(transfer(0, Some(1), true)[37], !joybus_data_crc(&[1; 32]));
    with_executor(|e| assert_eq!(e.controller_pak(0).unwrap().raw_image(), original));
    set_controller_port_state(0, fn64_runtime::PortState::StandardControllerRumblePak);
    for addr in [0x8000, 0x8020, 0xbfe0] {
        assert_eq!(transfer(addr, None, false)[5..37], [0; 32]);
        transfer(addr, Some(0x80), false);
        assert_eq!(transfer(addr, None, false)[5..37], [0x80; 32]);
        transfer(addr, Some(0), false);
    }
    for addr in [0xc000, 0xc020, 0xffe0] {
        transfer(addr, Some(1), true);
        assert!(!rumble_active(0));
        transfer(addr, Some(1), false);
        assert!(rumble_active(0));
        assert_eq!(transfer(addr, None, false)[5..37], [1; 32]);
        transfer(addr, Some(0), false);
    }
}

#[test]
fn deferred_eeprom_resolver_attaches_and_answers_first_channel_4_probe() {
    use std::cell::Cell;
    use std::rc::Rc;

    reset_controller_manager();
    load_rom(vec![0; 0x100]);
    configure_no_cartridge_save();

    let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
    // Write a sentinel MIPS word into RDRAM at offset 0x1000 so we verify
    // native-word readout from live guest RDRAM.
    let sentinel: u32 = 0x3042_C000;
    rdram[0x1000..0x1004].copy_from_slice(&sentinel.to_ne_bytes());

    let calls = Rc::new(Cell::new(0u32));
    let calls_cb = Rc::clone(&calls);
    set_deferred_eeprom_resolver(move |words| {
        calls_cb.set(calls_cb.get() + 1);
        assert!(words.len() > 0x400);
        assert_eq!(words[0x400], sentinel);
        let storage = Box::new(fn64_runtime::InMemorySaveStorage::for_device(
            fn64_runtime::SaveType::Eeprom16k,
        ));
        Some((CartridgeSaveType::Eeprom16k, storage))
    });

    // Channel 4 identify command (skip channels 0..3 via four 0x00 bytes).
    let mut pif = [0u8; 64];
    pif[..10].copy_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x01, 0x03, 0x00, 0, 0, 0]);
    pif[10] = 0xFE;

    let ctx = DeferredEepromProbeContext {
        rdram: Some((rdram.as_ptr(), rdram.len())),
        pi_dma_epoch: 1,
    };
    let obs = crate::pi::with_pi_dma("deferred-probe-1", |dma| {
        try_execute_controller_pif(Cycles::new(1000), &mut pif, dma, ctx)
    });
    assert_eq!(calls.get(), 1, "resolver must run on first channel-4 probe");
    assert_eq!(
        obs.resolved_cartridge_save,
        Some(CartridgeSaveType::Eeprom16k)
    );
    assert_eq!(pif[5], 0x03, "no error flags on resolved EEPROM identify");
    assert_eq!(
        &pif[7..10],
        &[0x00, 0xC0, 0x00],
        "first channel-4 identify must immediately return 16K EEPROM ID"
    );

    // A second channel-4 probe must NOT re-invoke the disarmed resolver.
    let mut pif2 = [0u8; 64];
    pif2[..10].copy_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x01, 0x03, 0xFF, 0, 0, 0]);
    pif2[10] = 0xFE;
    let obs2 = crate::pi::with_pi_dma("deferred-probe-2", |dma| {
        try_execute_controller_pif(Cycles::new(2000), &mut pif2, dma, ctx)
    });
    assert_eq!(calls.get(), 1, "resolver must remain disarmed after attach");
    assert_eq!(obs2.resolved_cartridge_save, None);
    assert_eq!(&pif2[7..10], &[0x00, 0xC0, 0x00]);
}

#[test]
fn deferred_eeprom_resolver_respects_pi_dma_epoch_and_explicit_clear() {
    use std::cell::Cell;
    use std::rc::Rc;

    reset_controller_manager();
    load_rom(vec![0; 0x100]);
    configure_no_cartridge_save();

    let mut rdram = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
    let calls = Rc::new(Cell::new(0u32));
    let calls_cb = Rc::clone(&calls);
    set_deferred_eeprom_resolver(move |words| {
        calls_cb.set(calls_cb.get() + 1);
        if words.get(0x400).copied() == Some(0x3042_8000) {
            let storage = Box::new(fn64_runtime::InMemorySaveStorage::for_device(
                fn64_runtime::SaveType::Eeprom4k,
            ));
            Some((CartridgeSaveType::Eeprom4k, storage))
        } else {
            None
        }
    });

    let probe_ch4 = |rdram: &[u8], epoch: u64, at: u64| {
        let mut pif = [0u8; 64];
        pif[..10].copy_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x01, 0x03, 0x00, 0, 0, 0]);
        pif[10] = 0xFE;
        let ctx = DeferredEepromProbeContext {
            rdram: Some((rdram.as_ptr(), rdram.len())),
            pi_dma_epoch: epoch,
        };
        let obs = crate::pi::with_pi_dma("deferred-epoch", |dma| {
            try_execute_controller_pif(Cycles::new(at), &mut pif, dma, ctx)
        });
        (pif, obs)
    };

    // Before overlay load: returns NO_RESPONSE and records epoch 1.
    let (pif1, obs1) = probe_ch4(&rdram, 1, 1_000);
    assert_eq!(calls.get(), 1);
    assert_eq!(obs1.resolved_cartridge_save, None);
    assert_eq!(pif1[5], 0x83, "unresolved channel-4 probe reports NO_RESPONSE");

    // Same epoch and < 1s later: must NOT rescan.
    let (pif2, _) = probe_ch4(&rdram, 1, 2_000);
    assert_eq!(calls.get(), 1, "must not rescan within same PI DMA epoch");
    assert_eq!(pif2[5], 0x83);

    // Overlay arrives via PI DMA (epoch advances to 2) -> rescans and attaches 4K EEPROM.
    rdram[0x1000..0x1004].copy_from_slice(&0x3042_8000u32.to_ne_bytes());
    let (pif3, obs3) = probe_ch4(&rdram, 2, 3_000);
    assert_eq!(calls.get(), 2, "must rescan once PI DMA epoch advances");
    assert_eq!(
        obs3.resolved_cartridge_save,
        Some(CartridgeSaveType::Eeprom4k)
    );
    assert_eq!(pif3[5], 0x03);
    assert_eq!(&pif3[7..10], &[0x00, 0x80, 0x00]);

    // Explicit configure_no_cartridge_save() clears any armed resolver.
    reset_controller_manager();
    load_rom(vec![0; 0x100]);
    let cleared_calls = Rc::new(Cell::new(0u32));
    let cleared_cb = Rc::clone(&cleared_calls);
    set_deferred_eeprom_resolver(move |_| {
        cleared_cb.set(cleared_cb.get() + 1);
        None
    });
    configure_no_cartridge_save();
    let (pif4, _) = probe_ch4(&rdram, 1, 1_000);
    assert_eq!(
        cleared_calls.get(),
        0,
        "configure_no_cartridge_save must clear any armed deferred resolver"
    );
    assert_eq!(pif4[5], 0x83);
}
