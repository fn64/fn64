use super::*;
use crate::test_support::*;
use fn64_runtime::{
    bounded_input_loopback, ControllerPollOrdinal, ControllerPort, ControllerPortSet,
    NetplaySessionId, PortState, SwapAccessory, CPU_CLOCK_HZ,
};

const P1: ControllerPort = ControllerPort::PORT_1;
const EMPTY: [u8; 3] = [0x05, 0x00, 0x02];
const CHANGED: [u8; 3] = [0x05, 0x00, 0x03];
const PRESENT: [u8; 3] = [0x05, 0x00, 0x01];
const PFS_ERR_NONE: u64 = 0;

fn boot(state: PortState) {
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    with_host(|host| *host = HostState::default());
    load_rom(vec![0; 0x100]);
    set_controller_port_state(0, state);
}

/// Boot with the player's pak retained and `state` inserted.
fn boot_with_pak(state: PortState) {
    boot(PortState::StandardControllerControllerPak);
    set_controller_port_state(0, state);
}

fn wait(cycles: u64) {
    crate::advance_virtual_time(crate::sim_time() + cycles);
}

fn stored() -> std::io::Result<()> {
    Ok(())
}

fn not_called() -> std::io::Result<()> {
    panic!("nothing in the slot needs storing")
}

fn still_waiting(step: SwapStep) -> AccessorySwap {
    match step {
        SwapStep::Waiting(swap) => swap,
        other => panic!("the swap ended early: {other:?}"),
    }
}

fn empty_the_slot(accessory: SwapAccessory) -> AccessorySwap {
    let swap = AccessorySwap::request(P1, accessory).unwrap();
    wait(CPU_CLOCK_HZ / 2);
    let swap = still_waiting(swap.advance(stored));
    assert_eq!(port_state(), PortState::StandardControllerNoPak);
    swap
}

fn swap_to(accessory: SwapAccessory) {
    let swap = empty_the_slot(accessory);
    wait(CPU_CLOCK_HZ);
    assert_eq!(swap.advance(not_called), SwapStep::Inserted);
}

fn port_state() -> PortState {
    with_executor(|exec| exec.pif().port_state(0))
}

fn run_frame(frame: &[u8]) -> [u8; 64] {
    let mut packet = [0u8; 64];
    packet[..frame.len()].copy_from_slice(frame);
    packet[frame.len()] = 0xFE;
    crate::pi::with_pi_dma("accessory swap test", |pi_dma| {
        execute_controller_pif(Cycles::new(crate::sim_time()), &mut packet, pi_dma)
    });
    packet
}

fn identify(command: u8) -> [u8; 3] {
    run_frame(&[1, 3, command, 0, 0, 0])[3..6]
        .try_into()
        .unwrap()
}

fn read_frame(address: u16) -> [u8; 38] {
    let encoded = (address | u16::from(accessory_address_crc(address))).to_be_bytes();
    let mut frame = [0u8; 38];
    frame[..5].copy_from_slice(&[3, 33, 0x02, encoded[0], encoded[1]]);
    frame
}

fn write_frame(address: u16, data: [u8; 32]) -> [u8; 38] {
    let encoded = (address | u16::from(accessory_address_crc(address))).to_be_bytes();
    let mut frame = [0u8; 38];
    frame[..5].copy_from_slice(&[35, 1, 0x03, encoded[0], encoded[1]]);
    frame[5..37].copy_from_slice(&data);
    frame
}

/// The 32 bytes in a read's reply and whether their CRC says an accessory
/// answered.
fn read_reply(reply: &[u8]) -> ([u8; 32], bool) {
    let data: [u8; 32] = reply[5..37].try_into().unwrap();
    let answered = reply[37] == joybus_data_crc(&data);
    assert!(answered || reply[37] == !joybus_data_crc(&data));
    (data, answered)
}

fn read_block(address: u16) -> ([u8; 32], bool) {
    read_reply(&run_frame(&read_frame(address)))
}

fn write_block(address: u16, data: [u8; 32]) -> bool {
    run_frame(&write_frame(address, data))[37] == joybus_data_crc(&data)
}

const TO_PIF: u64 = 1;
const FROM_PIF: u64 = 0;

fn start_si_dma(rdram: &mut [u8], direction: u64) {
    let mut ctx = ctx_zeroed();
    ctx.r4 = direction;
    ctx.r5 = 0x8000_0000;
    unsafe { __osSiRawStartDma_recomp(rdram.as_mut_ptr(), &mut ctx) };
    assert_eq!(ctx.r2, 0);
}

fn finish_si_dma() {
    crate::advance_virtual_time(crate::next_device_deadline().unwrap());
}

/// Stage `frame` in PIF RAM through the guest's own SI write.
fn stage_frame(rdram: &mut [u8], frame: &[u8]) {
    let mut view = fn64_runtime::RdramViewMut::from_storage(rdram);
    let end = [(frame.len(), 0xFE), (63, 0x01)];
    for (offset, byte) in frame.iter().copied().enumerate().chain(end) {
        view.write_u8(RdramAddr::from_offset(offset as u32), byte);
    }
    start_si_dma(rdram, TO_PIF);
    finish_si_dma();
}

/// Run the staged frame; `during` happens while its SI DMA is still pending.
fn run_staged_frame(rdram: &mut [u8], during: impl FnOnce()) -> [u8; 64] {
    start_si_dma(rdram, FROM_PIF);
    during();
    finish_si_dma();
    let view = fn64_runtime::RdramView::from_storage(rdram);
    std::array::from_fn(|i| view.read_u8(RdramAddr::from_offset(i as u32)))
}

fn pak_image() -> Vec<u8> {
    with_executor(|exec| {
        exec.retained_controller_pak(0)
            .unwrap()
            .raw_image()
            .to_vec()
    })
}

#[test]
fn raw_status_reports_a_swap_as_removed_then_changed_once_then_present() {
    for command in [0x00, 0xFF] {
        for (from, to) in [
            (
                PortState::StandardControllerControllerPak,
                SwapAccessory::RumblePak,
            ),
            (
                PortState::StandardControllerRumblePak,
                SwapAccessory::ControllerPak,
            ),
        ] {
            boot_with_pak(from);
            assert_eq!(identify(command), PRESENT, "before any swap");
            let swap = empty_the_slot(to);
            assert_eq!(identify(command), EMPTY);
            assert_eq!(
                identify(command),
                EMPTY,
                "asking does not clear an empty slot"
            );
            wait(CPU_CLOCK_HZ - 1);
            let swap = still_waiting(swap.advance(not_called));
            assert_eq!(identify(command), EMPTY);
            wait(1);
            assert_eq!(swap.advance(not_called), SwapStep::Inserted);
            assert_eq!(port_state(), to.port_state());
            assert_eq!(identify(command), CHANGED);
            assert_eq!(identify(command), PRESENT);
        }
    }
}

#[test]
fn an_unidentified_accessory_answers_like_an_empty_slot_and_buttons_keep_working() {
    boot_with_pak(PortState::StandardControllerRumblePak);
    set_controller_state(0, 0x9000, -3, 7);
    assert!(write_block(0xC000, [1; 32]));
    assert!(rumble_active(0));
    let before = pak_image();
    let buttons = || run_frame(&[1, 4, 0x01, 0, 0, 0, 0])[3..7].to_vec();

    let swap = empty_the_slot(SwapAccessory::ControllerPak);
    assert!(!rumble_active(0), "pulling the Rumble Pak stops its motor");
    assert_eq!(read_block(0x20), ([0; 32], false));
    assert!(!write_block(0x4000, [0x5A; 32]));
    assert_eq!(buttons(), [0x90, 0x00, 0xFD, 0x07]);

    wait(CPU_CLOCK_HZ);
    assert_eq!(swap.advance(not_called), SwapStep::Inserted);
    assert_eq!(read_block(0x20), ([0; 32], false));
    assert!(!write_block(0x4000, [0x5A; 32]));
    assert_eq!(buttons(), [0x90, 0x00, 0xFD, 0x07]);
    assert_eq!(pak_image(), before);

    assert_eq!(identify(0x00), CHANGED);
    assert!(read_block(0x20).1);
    assert!(write_block(0x4000, [0x5A; 32]));
    assert_eq!(read_block(0x4000), ([0x5A; 32], true));

    swap_to(SwapAccessory::RumblePak);
    assert_eq!(read_block(0x8000), ([0; 32], false));
    assert!(!write_block(0xC000, [1; 32]));
    assert!(!rumble_active(0));
    assert_eq!(identify(0x00), CHANGED);
    assert_eq!(read_block(0x8000), ([0; 32], true));
    assert!(write_block(0x8020, [0x80; 32]));
    assert_eq!(read_block(0x8000), ([0x80; 32], true));
    assert!(write_block(0xC000, [1; 32]));
    assert!(rumble_active(0));
}

#[test]
fn a_pak_swapped_out_and_back_keeps_its_bytes_and_loses_its_bank_latch() {
    boot(PortState::StandardControllerNoPak);
    set_controller_pak_bank_count(0, fn64_runtime::ControllerPakBankCount::new(2).unwrap());
    with_executor(|exec| {
        let key = fn64_runtime::PfsKey {
            company_code: 1,
            game_code: 2,
            game_name: [3; 16],
            ext_name: [4; 4],
        };
        exec.controller_pak_mut(0)
            .unwrap()
            .allocate(key, 256)
            .unwrap();
    });
    assert!(write_block(0x8000, [1; 32]));
    assert_eq!(
        with_executor(|exec| exec.controller_pak(0).unwrap().active_bank()),
        1
    );
    let before = pak_image();
    swap_to(SwapAccessory::RumblePak);
    swap_to(SwapAccessory::ControllerPak);
    assert_eq!(pak_image(), before);
    assert_eq!(
        with_executor(|exec| exec.controller_pak(0).unwrap().active_bank()),
        0
    );
}

#[test]
fn a_pak_the_game_keeps_writing_stays_in() {
    boot(PortState::StandardControllerControllerPak);
    let mut swap = AccessorySwap::request(P1, SwapAccessory::RumblePak).unwrap();
    // One write every 0.4 s: never half a second of quiet.
    for _ in 0..7 {
        wait(CPU_CLOCK_HZ * 2 / 5);
        assert!(write_block(0x4000, [0x77; 32]));
        swap = still_waiting(swap.advance(not_called));
        // Storing the pak in between does not make it look quiet.
        crate::flush_controller_pak(0, |_| Ok(())).unwrap();
        assert_eq!(port_state(), PortState::StandardControllerControllerPak);
    }
    wait(CPU_CLOCK_HZ * 2 / 5);
    assert!(write_block(0x4000, [0x78; 32]));
    assert_eq!(
        swap.advance(not_called),
        SwapStep::Refused(SwapRefusal::StillWriting)
    );
    assert_eq!(port_state(), PortState::StandardControllerControllerPak);
    assert_eq!(identify(0x00), PRESENT);
}

#[test]
fn a_pak_that_goes_quiet_comes_out_half_a_second_after_the_last_write() {
    boot(PortState::StandardControllerControllerPak);
    let swap = AccessorySwap::request(P1, SwapAccessory::RumblePak).unwrap();
    wait(CPU_CLOCK_HZ / 4);
    assert!(write_block(0x4000, [0x77; 32]));
    let swap = still_waiting(swap.advance(not_called));
    wait(CPU_CLOCK_HZ / 2 - 1);
    let swap = still_waiting(swap.advance(not_called));
    wait(1);
    let mut image = None;
    let swap = still_waiting(swap.advance(|| {
        crate::flush_controller_pak(0, |bytes| {
            image = Some(bytes.to_vec());
            Ok(())
        })
    }));
    assert_eq!(port_state(), PortState::StandardControllerNoPak);
    assert_eq!(image, Some(pak_image()));
    wait(CPU_CLOCK_HZ);
    assert_eq!(swap.advance(not_called), SwapStep::Inserted);
}

#[test]
fn a_pak_with_half_written_notes_stays_in_unless_the_game_never_touched_it() {
    boot(PortState::StandardControllerControllerPak);
    // The primary file table without its copy, as between two of a save's writes.
    assert!(write_block(0x100, [0x00; 32]));
    let mut swap = AccessorySwap::request(P1, SwapAccessory::RumblePak).unwrap();
    for _ in 0..2 {
        wait(CPU_CLOCK_HZ);
        swap = still_waiting(swap.advance(not_called));
    }
    wait(CPU_CLOCK_HZ);
    assert_eq!(
        swap.advance(not_called),
        SwapStep::Refused(SwapRefusal::UnfinishedNotes)
    );
    assert_eq!(port_state(), PortState::StandardControllerControllerPak);

    // The same bytes from the player's file are not this game's save in progress.
    let damaged = fn64_runtime::ControllerPak::from_raw_image(pak_image().into()).unwrap();
    assert!(!damaged.notes_are_consistent());
    boot(PortState::StandardControllerNoPak);
    crate::attach_controller_pak(0, damaged);
    swap_to(SwapAccessory::RumblePak);
}

#[test]
fn a_failed_store_keeps_the_pak_in() {
    boot(PortState::StandardControllerControllerPak);
    let swap = AccessorySwap::request(P1, SwapAccessory::RumblePak).unwrap();
    wait(CPU_CLOCK_HZ / 2);
    let step = swap.advance(|| Err(std::io::Error::other("disk full")));
    assert_eq!(
        step,
        SwapStep::Refused(SwapRefusal::NotStored("disk full".into()))
    );
    assert_eq!(port_state(), PortState::StandardControllerControllerPak);
    assert_eq!(identify(0x00), PRESENT);
    assert!(read_block(0x20).1);
}

#[test]
fn impossible_swaps_are_refused_without_touching_the_port() {
    use SwapAccessory::{ControllerPak, RumblePak};
    for (state, accessory, refusal) in [
        (
            PortState::Absent,
            RumblePak,
            SwapRefusal::NoSwappableAccessory,
        ),
        (
            PortState::VoiceRecognitionUnit,
            RumblePak,
            SwapRefusal::NoSwappableAccessory,
        ),
        (
            PortState::StandardControllerTransferPak,
            RumblePak,
            SwapRefusal::NoSwappableAccessory,
        ),
        (
            PortState::StandardControllerRumblePak,
            RumblePak,
            SwapRefusal::AlreadyInserted,
        ),
        (
            PortState::StandardControllerControllerPak,
            ControllerPak,
            SwapRefusal::AlreadyInserted,
        ),
        (
            PortState::StandardControllerRumblePak,
            ControllerPak,
            SwapRefusal::NoControllerPak,
        ),
    ] {
        boot(state);
        assert_eq!(
            AccessorySwap::request(P1, accessory),
            Err(refusal),
            "{state:?}"
        );
        assert_eq!(port_state(), state);
    }
}

#[test]
fn a_staged_frame_reread_during_a_swap_follows_the_slot_and_never_holds_the_swap() {
    boot_with_pak(PortState::StandardControllerRumblePak);
    let mut rdram = vec![0u8; 0x200];
    stage_frame(&mut rdram, &[1, 3, 0x00, 0, 0, 0]);
    let reread = |rdram: &mut Vec<u8>, during: &mut dyn FnMut()| -> [u8; 3] {
        run_staged_frame(rdram, during)[3..6].try_into().unwrap()
    };

    assert_eq!(reread(&mut rdram, &mut || {}), PRESENT);
    let mut swap = Some(AccessorySwap::request(P1, SwapAccessory::ControllerPak).unwrap());
    // Both edges fall while the reread's SI DMA is still in flight.
    let removed = reread(&mut rdram, &mut || {
        swap = Some(still_waiting(swap.take().unwrap().advance(not_called)));
    });
    assert_eq!(removed, EMPTY);
    wait(CPU_CLOCK_HZ);
    let inserted = reread(&mut rdram, &mut || {
        assert_eq!(swap.take().unwrap().advance(not_called), SwapStep::Inserted);
    });
    assert_eq!(inserted, CHANGED);
    assert_eq!(reread(&mut rdram, &mut || {}), PRESENT);
}

/// Interleaving: the game's pak read or write is on its way through the SI when
/// the slot is emptied, and again when it is filled. Neither command may reach
/// a pak that is not in the slot or that the game has not identified, and the
/// reply must say so, so that the game does not take its write for done.
#[test]
fn a_swap_during_a_pending_pak_transfer_refuses_it_and_leaves_the_pak_whole() {
    const ADDRESS: u16 = 0x4000;
    const OLD: [u8; 32] = [0x5A; 32];
    const NEW: [u8; 32] = [0xA5; 32];
    let refused_read = |reply: &[u8]| assert_eq!(read_reply(reply), ([0; 32], false));
    let refused_write = |reply: &[u8]| assert_eq!(reply[37], !joybus_data_crc(&NEW));
    let (read, write) = (read_frame(ADDRESS), write_frame(ADDRESS, NEW));
    type Check<'a> = &'a dyn Fn(&[u8]);
    let transfers: [(&[u8], Check); 2] = [(&read, &refused_read), (&write, &refused_write)];
    for (frame, assert_refused) in transfers {
        boot(PortState::StandardControllerControllerPak);
        assert!(write_block(ADDRESS, OLD));
        let before = pak_image();
        let writes = || with_executor(|exec| exec.retained_controller_pak(0).unwrap().writes());
        let writes_before = writes();
        let mut rdram = vec![0u8; 0x200];

        let mut file = None;
        let swap = AccessorySwap::request(P1, SwapAccessory::RumblePak).unwrap();
        wait(CPU_CLOCK_HZ / 2);
        stage_frame(&mut rdram, frame);
        let mut out = None;
        let reply = run_staged_frame(&mut rdram, || {
            out = Some(still_waiting(swap.advance(|| {
                crate::flush_controller_pak(0, |bytes| {
                    file = Some(bytes.to_vec());
                    Ok(())
                })
            })));
        });
        assert_eq!(port_state(), PortState::StandardControllerNoPak);
        assert_refused(&reply);
        assert_eq!(file.as_ref(), Some(&before), "the player's file");
        assert_eq!(pak_image(), before);
        wait(CPU_CLOCK_HZ);
        assert_eq!(out.unwrap().advance(not_called), SwapStep::Inserted);

        let back = empty_the_slot(SwapAccessory::ControllerPak);
        wait(CPU_CLOCK_HZ);
        stage_frame(&mut rdram, frame);
        let reply = run_staged_frame(&mut rdram, || {
            assert_eq!(back.advance(not_called), SwapStep::Inserted);
        });
        assert_refused(&reply);
        assert_eq!(pak_image(), before);
        assert_eq!(writes(), writes_before);

        assert_eq!(identify(0x00), CHANGED);
        assert_eq!(read_block(ADDRESS), (OLD, true));
        stage_frame(&mut rdram, &write);
        let reply = run_staged_frame(&mut rdram, || {});
        assert_eq!(reply[37], joybus_data_crc(&NEW), "the game's retry");
        assert_eq!(read_block(ADDRESS), (NEW, true));
    }
}

#[test]
fn no_swap_starts_while_another_source_owns_the_controllers() {
    boot_with_pak(PortState::StandardControllerRumblePak);
    let session = NetplaySessionId::from_bytes([0x53; 16]);
    let ports = ControllerPortSet::from_ports([P1]);
    let first = ControllerPollOrdinal::new(0);
    let capacity = std::num::NonZeroUsize::new(1).unwrap();
    let (_ingress, source) = bounded_input_loopback(session, ports, capacity, first).unwrap();
    let guard =
        AuthoritativeControllerInput::install(Box::new(source), session, ports, first).unwrap();
    // Port 2 is not one of the source's ports, and is refused too.
    for port in [P1, ControllerPort::PORT_2] {
        assert_eq!(
            AccessorySwap::request(port, SwapAccessory::ControllerPak),
            Err(SwapRefusal::InputIsAuthoritative)
        );
    }
    assert_eq!(port_state(), PortState::StandardControllerRumblePak);
    assert_eq!(identify(0x00), PRESENT);
    drop(guard);
    swap_to(SwapAccessory::ControllerPak);
}

/// Register the SI completion queue at `0x8000_0008` and `channels` ports.
fn controller_manager(rdram: &mut [u8], channels: u8) -> RdramAddr {
    let queue = RdramAddr::from_offset(8);
    with_executor(|exec| {
        exec.create_mesg_queue(queue, 1);
        exec.set_event_mesg(5, queue, 0xCAFE);
    });
    unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
    with_host(|host| {
        assert!(host.controller_manager.initialize());
        host.controller_manager.set_channels(channels);
    });
    queue
}

#[test]
fn only_an_executed_query_consumes_the_change_and_its_reply_can_be_read_again() {
    boot_with_pak(PortState::StandardControllerRumblePak);
    let rdram = crate::test_support::process_lifetime_rdram_with_len(0x100);
    let queue = controller_manager(rdram, 1);
    swap_to(SwapAccessory::ControllerPak);

    let mut start = ctx_zeroed();
    start.r4 = 0x8000_0008;
    unsafe { osContStartQuery_recomp(rdram.as_mut_ptr(), &mut start) };
    assert_eq!(start.r2, 0);
    unsafe { osContStartQuery_recomp(rdram.as_mut_ptr(), &mut start) };
    assert_ne!(start.r2, 0, "a busy SI refuses the second query");
    let link = || with_executor(|exec| exec.pif().accessory_link(0));
    assert_eq!(link(), fn64_runtime::AccessoryLink::Unidentified);

    crate::advance_virtual_time(crate::next_device_deadline().unwrap());
    assert_eq!(
        link(),
        fn64_runtime::AccessoryLink::Identified { motor_ready: false }
    );
    with_executor(|exec| exec.recv_mesg(999, queue, false));
    let status = |rdram: &mut [u8]| {
        let mut get = ctx_zeroed();
        get.r4 = 0x8000_0040;
        unsafe { osContGetQuery_recomp(rdram.as_mut_ptr(), &mut get) };
        fn64_runtime::RdramView::from_storage(rdram).read_u8(RdramAddr::from_offset(0x40 + 2))
    };
    assert_eq!(status(rdram), 0x03);
    assert_eq!(
        status(rdram),
        0x03,
        "a getter decodes the same finished reply"
    );

    unsafe { osContStartQuery_recomp(rdram.as_mut_ptr(), &mut start) };
    crate::advance_virtual_time(crate::next_device_deadline().unwrap());
    assert_eq!(status(rdram), 0x01);
}

/// `osPfsIsPlug`'s mask when `meanwhile` runs after the guest submits the call
/// and before its SI query executes.
fn pak_mask(channels: u8, meanwhile: impl FnOnce()) -> u8 {
    let rdram = crate::test_support::process_lifetime_rdram_with_len(0x100);
    controller_manager(rdram, channels);
    let rdram_ptr = rdram.as_mut_ptr();
    let result = std::rc::Rc::new(std::cell::Cell::new(None));
    let thread_result = result.clone();
    spawn_test_thread(361, 10, move || {
        let mut probe = ctx_zeroed();
        probe.r4 = 0x8000_0008;
        probe.r5 = 0x8000_0060;
        unsafe { crate::osPfsIsPlug_recomp(rdram_ptr, &mut probe) };
        thread_result.set(Some(probe.r2));
    });
    assert!(crate::run_one_step());
    assert_eq!(result.get(), None);
    meanwhile();
    crate::advance_virtual_time(crate::next_device_deadline().unwrap());
    crate::run_to_idle();
    assert_eq!(result.get(), Some(0));
    let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram_ptr) };
    unsafe { storage.read_u8(RdramAddr::from_offset(0x60)) }
}

/// Interleaving: the guest starts `osPfsIsPlug`, the host changes port 1, then
/// the SI query executes. A swapped port answers with what the query found.
#[test]
fn pfs_is_plug_reports_the_slot_its_query_found_on_a_swapped_port() {
    let port_two = PortState::StandardControllerRumblePak;
    boot_with_pak(PortState::StandardControllerRumblePak);
    set_controller_port_state(1, port_two);
    let removed = pak_mask(2, || {
        let swap = AccessorySwap::request(P1, SwapAccessory::ControllerPak).unwrap();
        let _swap = still_waiting(swap.advance(not_called));
    });
    assert_eq!(removed, 0b10);

    boot_with_pak(PortState::StandardControllerRumblePak);
    set_controller_port_state(1, port_two);
    let swap = empty_the_slot(SwapAccessory::ControllerPak);
    wait(CPU_CLOCK_HZ);
    let inserted = pak_mask(2, || {
        assert_eq!(swap.advance(not_called), SwapStep::Inserted);
    });
    assert_eq!(inserted, 0b11);
}

#[test]
fn pfs_is_plug_without_a_swap_answers_as_submitted() {
    // The initialized Voice unit's status bit is not a pak in the slot.
    boot(PortState::VoiceRecognitionUnit);
    with_executor(|exec| exec.voice_unit_mut(0).unwrap().initialize());
    set_controller_port_state(1, PortState::StandardControllerControllerPak);
    assert_eq!(pak_mask(2, || {}), 0b10);

    // A host that reconfigures a port in between is not swapping an accessory.
    boot(PortState::StandardControllerNoPak);
    set_controller_port_state(1, PortState::StandardControllerControllerPak);
    let reconfigured = pak_mask(2, || {
        set_controller_port_state(1, PortState::StandardControllerNoPak);
    });
    assert_eq!(reconfigured, 0b10);
}

/// Interleaving: two requests are accepted before either has emptied the slot.
#[test]
fn only_one_of_two_swaps_requested_for_a_port_happens() {
    for state in [
        PortState::StandardControllerRumblePak,
        PortState::StandardControllerControllerPak,
    ] {
        boot_with_pak(state);
        let accessory = match state {
            PortState::StandardControllerRumblePak => SwapAccessory::ControllerPak,
            _ => SwapAccessory::RumblePak,
        };
        let first = AccessorySwap::request(P1, accessory).unwrap();
        let second = AccessorySwap::request(P1, accessory).unwrap();
        wait(CPU_CLOCK_HZ / 2);
        let first = still_waiting(first.advance(stored));
        assert_eq!(second.advance(not_called), SwapStep::Superseded);
        assert_eq!(
            AccessorySwap::request(P1, accessory),
            Err(SwapRefusal::AlreadySwapping)
        );
        wait(CPU_CLOCK_HZ);
        assert_eq!(first.advance(not_called), SwapStep::Inserted);
        assert_eq!(port_state(), accessory.port_state());
        assert_eq!(AccessorySwap::unfinished(P1), None);
    }
}

#[test]
fn a_swap_left_in_the_port_can_be_finished_without_its_first_handle() {
    boot_with_pak(PortState::StandardControllerRumblePak);
    let abandoned = empty_the_slot(SwapAccessory::ControllerPak);
    let resumed = AccessorySwap::unfinished(P1).expect("the port records the swap");
    assert_eq!(resumed, abandoned);
    wait(CPU_CLOCK_HZ - 1);
    let resumed = still_waiting(resumed.advance(not_called));
    wait(1);
    assert_eq!(resumed.advance(not_called), SwapStep::Inserted);
    assert_eq!(abandoned.advance(not_called), SwapStep::Superseded);
    assert_eq!(identify(0x00), CHANGED);
}

type Shim = unsafe extern "C" fn(*mut u8, *mut RecompContext);

fn call(rdram: &mut [u8], shim: Shim, r4: u64, r5: u64, r6: u64) -> u64 {
    let mut ctx = ctx_with(r4, r5, r6);
    unsafe { shim(rdram.as_mut_ptr(), &mut ctx) };
    ctx.r2
}

/// The libultra manual decides "a different pak" by comparing serial numbers,
/// and this is the same pak, so both open handles stay valid.
#[test]
fn pak_handles_fail_while_the_pak_is_out_and_work_again_once_it_is_back() {
    const FIRST: u64 = 0x8000_0040;
    const SECOND: u64 = 0x8000_0080;
    const FREE: u64 = 0x8000_00C0;
    boot(PortState::StandardControllerControllerPak);
    let mut rdram = vec![0u8; 0x100];
    for handle in [FIRST, SECOND] {
        assert_eq!(
            call(&mut rdram, crate::osPfsInitPak_recomp, 0, handle, 0),
            PFS_ERR_NONE
        );
    }
    let free = |rdram: &mut [u8]| {
        [FIRST, SECOND].map(|handle| call(rdram, crate::osPfsFreeBlocks_recomp, handle, FREE, 0))
    };
    assert_eq!(free(&mut rdram), [PFS_ERR_NONE; 2]);

    let swap = empty_the_slot(SwapAccessory::RumblePak);
    assert_eq!(free(&mut rdram), [u64::from(PFS_ERR_NOPACK); 2]);
    wait(CPU_CLOCK_HZ);
    assert_eq!(swap.advance(not_called), SwapStep::Inserted);
    assert_eq!(free(&mut rdram), [u64::from(PFS_ERR_DEVICE); 2]);

    let swap = empty_the_slot(SwapAccessory::ControllerPak);
    assert_eq!(free(&mut rdram), [u64::from(PFS_ERR_NOPACK); 2]);
    wait(CPU_CLOCK_HZ);
    assert_eq!(swap.advance(not_called), SwapStep::Inserted);
    assert_eq!(free(&mut rdram), [PFS_ERR_NONE; 2]);
    assert_eq!(identify(0x00), PRESENT, "a PFS call identified the pak");
}

#[test]
fn a_reinserted_rumble_pak_needs_motor_init_before_it_runs() {
    const PFS: u64 = 0x8000_0040;
    boot_with_pak(PortState::StandardControllerRumblePak);
    let mut rdram = vec![0u8; 0x100];
    let init = |rdram: &mut [u8]| call(rdram, osMotorInit_recomp, 0x8000_0008, PFS, 0);
    let start = |rdram: &mut [u8]| call(rdram, osMotorStart_recomp, PFS, 0, 0);
    assert_eq!(init(&mut rdram), 0);
    assert_eq!(start(&mut rdram), 0);
    assert!(rumble_active(0));

    let swap = empty_the_slot(SwapAccessory::ControllerPak);
    assert!(!rumble_active(0));
    assert_eq!(start(&mut rdram), u64::from(PFS_ERR_NOPACK));
    wait(CPU_CLOCK_HZ);
    assert_eq!(swap.advance(not_called), SwapStep::Inserted);
    assert_eq!(init(&mut rdram), u64::from(PFS_ERR_DEVICE));
    swap_to(SwapAccessory::RumblePak);

    assert_eq!(start(&mut rdram), u64::from(PFS_ERR_CONTRFAIL));
    assert_eq!(identify(0x00), CHANGED, "osMotorStart checks no status");
    assert_eq!(
        start(&mut rdram),
        u64::from(PFS_ERR_CONTRFAIL),
        "a query is not osMotorInit"
    );
    assert!(!rumble_active(0));
    assert_eq!(init(&mut rdram), 0);
    assert_eq!(start(&mut rdram), 0);
    assert!(rumble_active(0));
}
