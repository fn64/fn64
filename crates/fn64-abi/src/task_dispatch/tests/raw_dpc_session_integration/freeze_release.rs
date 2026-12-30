//! A graphics task that ends while the CPU holds DPC_STATUS.FREEZE, in the
//! order the #1026 stall was traced in: a direct SP_STATUS start, an RDRAM
//! command ring that opens at its end and wraps to its base, the FullSync
//! reached under FREEZE, then CLR_FREEZE. The existing latch test starts
//! through the task shim, reads DMEM and does not look at the DP interrupt.
//!
//! The stall needed one thing more: an earlier list that ended inside a
//! command, whose parked half outlived the list it belonged to.

use super::audio_priority_join::{dp_pending, write_imem_program};
use super::*;

const SP_STATUS: u64 = 0xffff_ffff_a404_0010;
const DPC_START: u64 = 0xffff_ffff_a410_0000;
const DPC_END: u64 = 0xffff_ffff_a410_0004;
const DPC_STATUS: u64 = 0xffff_ffff_a410_000c;
const SET_FREEZE: u32 = 0x08;
const CLR_FREEZE: u32 = 0x04;
/// CLR_HALT | CLR_BROKE | CLR_SSTEP | SET_INTR_BREAK.
const START_RSP: u32 = 0x125;
const CLR_SP_INTERRUPT: u32 = 0x08;
const SET_XBUS: u32 = 0x02;
const CLR_XBUS: u32 = 0x01;
const RING_BASE: u32 = 0x0800;
const RING_END: u32 = 0x1000;
const M_GFXTASK: u32 = 1;
/// Longer than any task or batch below.
const SETTLE_CYCLES: u64 = 1_000_000;

#[derive(Debug, PartialEq, Eq)]
struct Dpc {
    start: u32,
    current: u32,
    end: u32,
    status: u32,
}

fn dpc() -> Dpc {
    let state = with_host(|host| host.device_fabric.snapshot());
    Dpc {
        start: state.dpc_start,
        current: state.dpc_current,
        end: state.dpc_end,
        status: state.dpc_status,
    }
}

fn settle() {
    let _ = crate::advance_virtual_time(crate::sim_time() + SETTLE_CYCLES);
}

fn start_task(task_type: u32, program: &[u32]) {
    with_host(|host| {
        let memory = host.device_fabric.rsp_memory_mut();
        write_imem_program(memory, program);
        memory
            .write_bytes(
                fn64_runtime::RspMemAddr::from_parts(fn64_runtime::RspMemoryBank::Dmem, 0xfc0),
                &task_type.to_be_bytes(),
            )
            .unwrap();
    });
    crate::pi::set_live_sp_pc(0);
    assert!(crate::pi::write_live_device_mmio(SP_STATUS, START_RSP));
}

/// Start `program` as the guest does and run it to its SP completion.
fn run_task(task_type: u32, program: &[u32]) {
    start_task(task_type, program);
    settle();
    assert!(!lle_poll_pending(), "the task must have reached BREAK");
    assert_ne!(
        crate::pi::live_sp_status() & fn64_runtime::SP_STATUS_HALT,
        0,
        "the SP completion must have been delivered"
    );
    assert!(crate::pi::write_live_device_mmio(
        SP_STATUS,
        CLR_SP_INTERRUPT
    ));
}

/// Open the ring at its end, wrap to its base, then publish one END per
/// 8-byte step, as FIFO microcode does.
fn ring_program(end: u32) -> Vec<u32> {
    let mut program = vec![
        addiu_zero(1, 1),
        mtc0(1, 11),
        addiu_zero(2, RING_END),
        mtc0(2, 8),
        mtc0(2, 9),
        addiu_zero(3, RING_BASE),
        mtc0(3, 8),
    ];
    for step in (RING_BASE + 8..=end).step_by(8) {
        program.extend([addiu_zero(4, step), mtc0(4, 9)]);
    }
    program.push(0x0000_000d);
    program
}

/// Read DPC_STATUS as audio microcode does, then spin for several paced slices.
fn audio_program() -> [u32; 6] {
    [
        0x4001_5800,
        addiu_zero(1, 6000),
        0x2421_ffff,
        0x1420_fffe,
        0,
        0x0000_000d,
    ]
}

fn write_ring(rdram: &mut [u8], words: &[u32]) -> u32 {
    let bytes = words_to_rdram_bytes(words);
    let end = RING_BASE + bytes.len() as u32;
    rdram[RING_BASE as usize..end as usize].copy_from_slice(&bytes);
    end
}

/// Where a parked command starts, if one is held.
fn parked() -> Option<u32> {
    with_host(|host| {
        host.device_fabric
            .stalled_dpc()
            .map(|stalled| stalled.command_start)
    })
}

fn check_release(earlier_picture: bool, audio_before_clear: bool) {
    let words = one_load_block_then_full_sync_words();
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    let end = write_ring(&mut rdram, &words);
    register_threaded_session_backend(rdram.len());
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });

    if earlier_picture {
        run_task(M_GFXTASK, &ring_program(end));
        assert!(dp_pending(), "an unfrozen picture must raise DP");
        with_host(|host| {
            host.device_fabric
                .clear_interrupt(fn64_runtime::InterruptSource::Dp)
        });
    }
    assert!(crate::pi::write_live_device_mmio(DPC_STATUS, SET_FREEZE));

    run_task(M_GFXTASK, &ring_program(end));
    let latched = Dpc {
        start: RING_BASE,
        current: RING_BASE,
        end,
        status: fn64_runtime::DPC_STATUS_FREEZE,
    };
    assert_eq!(dpc(), latched, "after the frozen graphics task");
    assert!(!dp_pending(), "a frozen RDP reaches no FullSync");

    if audio_before_clear {
        run_task(M_AUDTASK, &audio_program());
        assert_eq!(dpc(), latched, "after the audio task");
    }

    assert!(crate::pi::write_live_device_mmio(DPC_STATUS, CLR_FREEZE));
    settle();
    let released = dpc();
    assert_eq!(
        (released.current, released.end, released.status),
        (end, end, 0),
        "CLR_FREEZE must run the kept range"
    );
    assert!(dp_pending(), "the released FullSync must raise DP");
    teardown();
}

#[test]
fn clear_freeze_after_the_task_ended_raises_dp() {
    check_release(false, false);
}

#[test]
fn clear_freeze_after_an_audio_task_raises_dp() {
    check_release(false, true);
}

#[test]
fn clear_freeze_after_an_earlier_picture_raises_dp() {
    check_release(true, false);
}

#[test]
fn clear_freeze_after_an_earlier_picture_and_an_audio_task_raises_dp() {
    check_release(true, true);
}

/// The #1026 stall. The first list ends inside a TextureRectangle, so its
/// release parks the half command. The second list starts at the ring's base
/// again and ends below that half, as the stalled game's did.
#[test]
fn a_parked_command_does_not_hold_back_the_next_rsp_list() {
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    register_threaded_session_backend(rdram.len());
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    let mut cut = one_load_block_words();
    cut.extend(one_load_block_words());
    cut.extend(&texrect_words_at(7, 0, 0, 3, 3)[..2]);
    let cut_end = write_ring(&mut rdram, &cut);
    assert!(crate::pi::write_live_device_mmio(DPC_STATUS, SET_FREEZE));
    run_task(M_GFXTASK, &ring_program(cut_end));
    assert!(crate::pi::write_live_device_mmio(DPC_STATUS, CLR_FREEZE));
    settle();
    assert_eq!(
        parked(),
        Some(cut_end - 8),
        "the half command must be parked"
    );
    assert!(!dp_pending(), "the first list has no FullSync");

    let end = write_ring(&mut rdram, &one_load_block_then_full_sync_words());
    assert!(end < cut_end - 8);
    assert!(crate::pi::write_live_device_mmio(DPC_STATUS, SET_FREEZE));
    run_task(M_GFXTASK, &ring_program(end));
    assert!(crate::pi::write_live_device_mmio(DPC_STATUS, CLR_FREEZE));
    settle();
    let released = dpc();
    assert_eq!(
        (released.current, released.end, released.status),
        (end, end, 0)
    );
    assert!(dp_pending(), "the second list's FullSync must raise DP");
    teardown();
}

/// Send `words` with one START and an END after each of `ends` words, and
/// return the colour image.
fn draw_in_parts(words: &[u32], ends: &[usize]) -> Vec<u8> {
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    register_session_backend_for_fills(rdram.len());
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    poison_fill_target(&mut rdram);
    write_ring(&mut rdram, words);
    assert!(crate::pi::write_live_device_mmio(DPC_START, RING_BASE));
    for end in ends {
        assert!(crate::pi::write_live_device_mmio(
            DPC_END,
            RING_BASE + (*end * 4) as u32
        ));
        settle();
    }
    assert_eq!(parked(), None, "the last END completes the list");
    let image = read_fill_target_logical(&rdram);
    teardown();
    image
}

/// A list exposed in two parts draws the picture it draws when sent whole,
/// wherever the first part ends. The second END resumes at the cut command,
/// so what is not drawn before it is never drawn.
///
/// LoadBlock changes the size of the tile it loads through, so the list sends
/// the size again before it draws with that tile.
#[test]
fn a_list_cut_anywhere_draws_the_same_picture() {
    let mut words = fill_load_and_copy_texrect_words();
    let after_load = words.len() - 8;
    words.splice(
        after_load..after_load,
        set_tile_size_words(7, 7 << 2, 7 << 2),
    );
    let whole = draw_in_parts(&words, &[words.len()]);
    assert_ne!(whole, expected_whole_target_image(0x0842_1085));
    for cut in (2..words.len()).step_by(2) {
        let parts = draw_in_parts(&words, &[cut, words.len()]);
        assert_eq!(parts, whole, "first END after {cut} words");
    }
}

/// The commands before a cut one run when they are exposed, FullSync included.
#[test]
fn commands_before_a_cut_one_run_at_once() {
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    register_session_backend_for_fills(rdram.len());
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    poison_fill_target(&mut rdram);
    let mut words = whole_target_fill_words();
    words.extend([word(FULL_SYNC, 0), 0]);
    words.extend(&texrect_words_at(7, 0, 0, 3, 3)[..2]);
    let end = write_ring(&mut rdram, &words);
    assert!(crate::pi::write_live_device_mmio(DPC_START, RING_BASE));
    assert!(crate::pi::write_live_device_mmio(DPC_END, end));
    settle();
    assert_eq!(parked(), Some(end - 8));
    let stopped = dpc();
    assert_eq!((stopped.current, stopped.end), (end - 8, end));
    assert_eq!(
        read_fill_target_logical(&rdram),
        expected_whole_target_image(0x0842_1085)
    );
    assert!(dp_pending(), "the FullSync before the cut must raise DP");
    teardown();
}

fn dpc_write(register: u64, value: u32) {
    assert!(crate::pi::write_live_device_mmio(register, value));
}

fn register_process_rdram(rdram: &mut [u8]) {
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
}

/// Where the DP fetches a list from.
#[derive(Clone, Copy, Debug)]
enum Bus {
    Rdram,
    Xbus,
}

impl Bus {
    fn select(self) {
        if matches!(self, Self::Xbus) {
            dpc_write(DPC_STATUS, SET_XBUS);
        }
    }

    fn write(self, rdram: &mut [u8], start: u32, words: &[u32]) {
        match self {
            Self::Rdram => {
                let bytes = words_to_rdram_bytes(words);
                rdram[start as usize..start as usize + bytes.len()].copy_from_slice(&bytes);
            }
            Self::Xbus => with_host(|host| {
                host.device_fabric
                    .rsp_memory_mut()
                    .write_bytes(
                        fn64_runtime::RspMemAddr::from_parts(
                            fn64_runtime::RspMemoryBank::Dmem,
                            start as u16,
                        ),
                        &words_to_be_bytes(words),
                    )
                    .unwrap();
            }),
        }
    }
}

/// Expose `setup` and the first eight bytes of a rectangle, put a FullSync
/// where those eight bytes were if `overwrite`, then expose the rest and half
/// of the next rectangle.
fn resume_rectangle(rdram: &mut [u8], bus: Bus, setup: &[u32], frozen: bool, overwrite: bool) {
    let rectangle = RING_BASE + (setup.len() * 4) as u32;
    let mut words = setup.to_vec();
    words.extend(texrect_words_at(7, 4, 2, 11, 4));
    words.extend(&texrect_words_at(7, 0, 0, 3, 3)[..2]);
    bus.write(rdram, RING_BASE, &words);
    bus.select();
    dpc_write(DPC_START, RING_BASE);
    dpc_write(DPC_END, rectangle + 8);
    settle();
    assert_eq!(parked(), Some(rectangle));
    if overwrite {
        bus.write(rdram, rectangle, &[word(FULL_SYNC, 0), 0]);
    }
    if frozen {
        dpc_write(DPC_STATUS, SET_FREEZE);
    }
    dpc_write(DPC_END, rectangle + 24);
    if frozen {
        assert_eq!(parked(), Some(rectangle), "FREEZE only latches END");
        dpc_write(DPC_STATUS, CLR_FREEZE);
    }
    settle();
    assert_eq!(parked(), Some(rectangle + 16));
    let stopped = dpc();
    assert_eq!(
        (stopped.current, stopped.end),
        (rectangle + 16, rectangle + 24)
    );
}

/// The bytes exposed by an END are fetched then. What the guest writes over
/// them before the next END is not part of the command.
#[test]
fn a_resumed_command_keeps_the_bytes_it_was_exposed_with() {
    let mut setup = fill_load_and_copy_texrect_words();
    let after_load = setup.len() - 8;
    setup.splice(
        after_load..after_load,
        set_tile_size_words(7, 7 << 2, 7 << 2),
    );
    setup.truncate(setup.len() - 4);
    let draw = |bus, frozen, overwrite| {
        crate::load_rom(Vec::new());
        let mut rdram = rdram_with_texture_source();
        register_session_backend_for_fills(rdram.len());
        register_process_rdram(&mut rdram);
        poison_fill_target(&mut rdram);
        resume_rectangle(&mut rdram, bus, &setup, frozen, overwrite);
        let result = (read_fill_target_logical(&rdram), dp_pending());
        teardown();
        result
    };
    for bus in [Bus::Rdram, Bus::Xbus] {
        for frozen in [false, true] {
            let kept = draw(bus, frozen, false);
            assert_ne!(kept.0, expected_whole_target_image(0x0842_1085));
            assert!(
                draw(bus, frozen, true) == kept && !kept.1,
                "{bus:?}, frozen {frozen}: the overwritten bytes were drawn"
            );
        }
    }
}

type CapturedLists = std::rc::Rc<std::cell::RefCell<Vec<Vec<u32>>>>;

/// A backend without a raw-DPC session. It keeps the commands it is given and
/// marks guest memory, so a test sees what ran and that its output lands.
struct CommandLog(CapturedLists);

const LOG_MARK: usize = 0x9000;

impl fn64_render::RenderBackend for CommandLog {
    fn create(&mut self, _: &fn64_render::RenderConfig) -> Result<(), fn64_render::RenderError> {
        Ok(())
    }

    fn observe_non_rdp_write16(
        &mut self,
        _: fn64_render::NonRdpWrite16,
    ) -> fn64_render::NonRdpWrite16Disposition {
        fn64_render::NonRdpWrite16Disposition::NoRustHiddenSidecar
    }

    fn process_task(
        &mut self,
        _: &mut [u8],
        _: &mut fn64_runtime::RspMemory,
        _: &fn64_render::OsTask,
        _: u32,
    ) -> Result<fn64_render::FrameStatus, fn64_render::RenderError> {
        unreachable!("this test sends no RSP task")
    }

    fn last_dp_full_sync(&self) -> fn64_render::DpFullSyncStatus {
        let sync = word(FULL_SYNC, 0);
        if self.0.borrow().last().unwrap().contains(&sync) {
            fn64_render::DpFullSyncStatus::Reached
        } else {
            fn64_render::DpFullSyncStatus::NotReached
        }
    }

    fn present(
        &mut self,
        _: fn64_render::PresentRequest<'_>,
    ) -> Result<(), fn64_render::RenderError> {
        Ok(())
    }

    fn resize(&mut self, _: u32, _: u32) {}

    fn supported_ucodes(&self) -> &[fn64_render::UcodeId] {
        &[]
    }
}

impl fn64_render::RawDpcBackend for CommandLog {
    fn process_rdp_commands(
        &mut self,
        rdram: &mut [u8],
        start: u32,
        end: u32,
        _: u32,
        _: bool,
    ) -> Result<fn64_render::FrameStatus, fn64_render::RenderError> {
        let commands = rdram[start as usize..end as usize]
            .chunks_exact(4)
            .map(|bytes| u32::from_ne_bytes(bytes.try_into().unwrap()))
            .collect();
        self.0.borrow_mut().push(commands);
        rdram[LOG_MARK] += 1;
        Ok(fn64_render::FrameStatus::Complete)
    }
}

impl fn64_render::SettingsSink for CommandLog {}

#[test]
fn a_resumed_command_keeps_its_bytes_on_the_route_without_a_session() {
    for bus in [Bus::Rdram, Bus::Xbus] {
        for frozen in [false, true] {
            crate::load_rom(Vec::new());
            let mut rdram = vec![0; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
            let lists = CapturedLists::default();
            set_render_backend(
                Box::new(CommandLog(std::rc::Rc::clone(&lists))),
                rdram.len(),
            );
            register_process_rdram(&mut rdram);
            resume_rectangle(&mut rdram, bus, &load_sync(), frozen, true);
            assert_eq!(
                *lists.borrow(),
                [
                    load_sync().to_vec(),
                    texrect_words_at(7, 4, 2, 11, 4).to_vec()
                ],
                "{bus:?}, frozen {frozen}"
            );
            assert_eq!(rdram[LOG_MARK], 2, "both lists' output reaches the guest");
            if matches!(bus, Bus::Rdram) {
                let first = u32::from_ne_bytes(rdram[0x808..0x80c].try_into().unwrap());
                assert_eq!(first, word(FULL_SYNC, 0), "guest memory keeps its bytes");
            }
            assert!(!dp_pending());
            teardown();
        }
    }
}

/// Park the first half of a rectangle at the ring's base and freeze the DP.
fn park_then_freeze(rdram: &mut [u8]) {
    let end = write_ring(rdram, &texrect_words_at(7, 0, 0, 3, 3)[..2]);
    dpc_write(DPC_START, RING_BASE);
    dpc_write(DPC_END, end);
    settle();
    assert_eq!(parked(), Some(RING_BASE));
    dpc_write(DPC_STATUS, SET_FREEZE);
}

/// A CPU START waits for its END. A freeze release between the two neither
/// uses it up nor fetches the half command it replaced.
#[test]
fn a_release_between_start_and_end_keeps_the_new_start() {
    const NEW_LIST: u32 = 0x400;
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    register_session_backend_for_fills(rdram.len());
    register_process_rdram(&mut rdram);
    park_then_freeze(&mut rdram);
    Bus::Rdram.write(&mut rdram, NEW_LIST, &[word(FULL_SYNC, 0), 0]);
    dpc_write(DPC_START, NEW_LIST);
    assert_eq!(parked(), None);
    dpc_write(DPC_STATUS, CLR_FREEZE);
    settle();
    assert_eq!(parked(), None, "the replaced half must stay dropped");
    assert_eq!(dpc().status, fn64_runtime::DPC_STATUS_START_VALID);
    dpc_write(DPC_END, NEW_LIST + 8);
    settle();
    let drawn = dpc();
    assert_eq!(
        (drawn.current, drawn.end, drawn.status),
        (NEW_LIST + 8, NEW_LIST + 8, 0)
    );
    assert!(dp_pending());
    teardown();
}

/// A new RSP list with no commands leaves nothing to clear the busy bits of
/// the half command it replaced.
#[test]
fn an_empty_rsp_list_after_a_parked_command_leaves_the_dp_idle() {
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    register_session_backend_for_fills(rdram.len());
    register_process_rdram(&mut rdram);
    park_then_freeze(&mut rdram);
    run_task(
        M_GFXTASK,
        &[addiu_zero(1, RING_END), mtc0(1, 8), mtc0(1, 9), 0xd],
    );
    assert_eq!(dpc().status, fn64_runtime::DPC_STATUS_FREEZE);
    dpc_write(DPC_STATUS, CLR_FREEZE);
    settle();
    let idle = dpc();
    assert_eq!(
        (idle.current, idle.end, idle.status),
        (RING_END, RING_END, 0)
    );
    assert!(!with_host(|host| host.device_fabric.snapshot().dp_busy));
    teardown();
}

/// When the guest changes the command bus, relative to CLR_FREEZE.
#[derive(Clone, Copy, Debug)]
enum BusChange {
    BeforeRelease,
    WithRelease,
    AfterRelease,
}

/// The rest of a parked command was accepted on the old bus. A release that
/// also changes the bus finishes it from there, and the new bus serves the
/// START that waits for its END.
#[test]
fn a_bus_change_at_the_release_leaves_the_parked_command_on_its_own_bus() {
    const NEW_LIST: u32 = 0x400;
    for (old_bus, new_bus, change_bus) in [
        (Bus::Rdram, Bus::Xbus, SET_XBUS),
        (Bus::Xbus, Bus::Rdram, CLR_XBUS),
    ] {
        for order in [
            BusChange::AfterRelease,
            BusChange::BeforeRelease,
            BusChange::WithRelease,
        ] {
            let case = format!("{old_bus:?} to {new_bus:?}, {order:?}");
            crate::load_rom(Vec::new());
            let mut rdram = vec![0; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
            let lists = CapturedLists::default();
            set_render_backend(
                Box::new(CommandLog(std::rc::Rc::clone(&lists))),
                rdram.len(),
            );
            register_process_rdram(&mut rdram);
            let mut old_list = texrect_words_at(7, 0, 0, 3, 3).to_vec();
            old_list.extend([word(FULL_SYNC, 0), 0]);
            old_bus.write(&mut rdram, RING_BASE, &old_list);
            new_bus.write(&mut rdram, NEW_LIST, &load_sync());

            old_bus.select();
            dpc_write(DPC_START, RING_BASE);
            dpc_write(DPC_END, RING_BASE + 8);
            settle();
            assert_eq!(parked(), Some(RING_BASE), "{case}");
            dpc_write(DPC_STATUS, SET_FREEZE);
            dpc_write(DPC_END, RING_BASE + 4 * old_list.len() as u32);
            dpc_write(DPC_START, NEW_LIST);
            match order {
                BusChange::BeforeRelease => {
                    dpc_write(DPC_STATUS, change_bus);
                    dpc_write(DPC_STATUS, CLR_FREEZE);
                }
                BusChange::WithRelease => dpc_write(DPC_STATUS, change_bus | CLR_FREEZE),
                BusChange::AfterRelease => {
                    dpc_write(DPC_STATUS, CLR_FREEZE);
                    settle();
                    dpc_write(DPC_STATUS, change_bus);
                }
            }
            settle();
            assert!(dp_pending(), "{case}: the released FullSync must raise DP");
            let new_mode = match new_bus {
                Bus::Rdram => 0,
                Bus::Xbus => fn64_runtime::DPC_STATUS_XBUS_DMEM_DMA,
            };
            assert_eq!(
                (parked(), dpc().status),
                (None, new_mode | fn64_runtime::DPC_STATUS_START_VALID),
                "{case}"
            );

            dpc_write(DPC_END, NEW_LIST + 8);
            settle();
            let done = dpc();
            // The second list has only LoadSync. PIPE_BUSY and START_GCLK
            // stay set until a FullSync on the new bus.
            assert_eq!(
                (done.current, done.end, done.status),
                (NEW_LIST + 8, NEW_LIST + 8, new_mode | 0x28),
                "{case}"
            );
            assert_eq!(*lists.borrow(), [old_list, load_sync().to_vec()], "{case}");
            teardown();
        }
    }
}

fn paced_program(cut: u32, end: u32, continuation: u32) -> [u32; 15] {
    // Six straight-line steps and 32765 two-step passes. The first
    // END lands on the slice limit, halfway through TextureRectangle.
    [
        addiu_zero(2, RING_BASE),
        mtc0(2, 8),
        addiu_zero(3, cut),
        addiu_zero(4, end),
        addiu_zero(1, 32765),
        0x2421_ffff,
        0x1420_fffe,
        0,
        mtc0(3, 9),
        continuation,
        0x4005_2000, // Sample SP_STATUS before a conditional BREAK.
        0x14a0_0002,
        0,
        0,
        0x0000_000d,
    ]
}

#[test]
fn paced_rsp_cut_inside_texrect_matches_uninterrupted_draw() {
    let mut words = fill_load_and_copy_texrect_words();
    let after_load = words.len() - 8;
    words.splice(
        after_load..after_load,
        set_tile_size_words(7, 7 << 2, 7 << 2),
    );
    let whole = draw_in_parts(&words, &[words.len()]);
    assert_ne!(whole, expected_whole_target_image(0x0842_1085));
    crate::teardown_and_reset_session();
    words.extend([word(FULL_SYNC, 0), 0]);
    for bus in [Bus::Rdram, Bus::Xbus] {
        crate::load_rom(Vec::new());
        let mut rdram = rdram_with_texture_source();
        register_session_backend_for_fills(rdram.len());
        register_process_rdram(&mut rdram);
        poison_fill_target(&mut rdram);
        bus.write(&mut rdram, RING_BASE, &words);
        bus.select();
        let end = RING_BASE + 4 * words.len() as u32;
        start_task(M_GFXTASK, &paced_program(end - 16, end, mtc0(4, 9)));
        let steps = with_suspended_rsp(|_, wait, steps, state| {
            assert!(matches!(wait, SuspendedRspWait::Paced));
            assert!(state.dp_submissions().is_empty());
            steps
        });
        assert_eq!(steps, Some(65537), "stop at the first complete END");
        assert_eq!(parked(), None);
        #[cfg(feature = "recomp-rs")]
        {
            use fn64_runtime::state_codec::{StateCodec, StateReader};
            let mut bytes = Vec::new();
            save_lle_poll().unwrap().encode(&mut bytes);
            abandon_lle_poll();
            let mut reader = StateReader::new(&bytes);
            load_lle_poll(StateCodec::decode(&mut reader).unwrap());
            reader.finish().unwrap();
        }
        settle();
        assert!(!lle_poll_pending());
        assert_eq!(dpc().current, end, "{bus:?}");
        assert!(dp_pending(), "{bus:?}");
        assert_eq!(read_fill_target_logical(&rdram), whole, "{bus:?}");
        crate::teardown_and_reset_session();
    }
}

#[test]
fn paced_rsp_cut_cannot_join_a_truncated_task_to_the_next_kick() {
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    register_session_backend(rdram.len());
    register_process_rdram(&mut rdram);
    let end = write_ring(&mut rdram, &texrect_words_at(7, 0, 0, 3, 3)[..2]);
    let program = paced_program(end, end + 8, 0x0000_000d);
    let refused = std::panic::catch_unwind(|| start_task(M_GFXTASK, &program));
    assert!(refused.is_err());
    let report = crate::session_crash().unwrap();
    assert!(report
        .message
        .contains("0x24 at 0x00000800 (8 of 16 bytes present)"));
    assert_eq!(parked(), None);
    crate::teardown_and_reset_session();

    crate::load_rom(Vec::new());
    register_session_backend(rdram.len());
    register_process_rdram(&mut rdram);
    assert!(!lle_poll_pending());
    assert_eq!(parked(), None);
    assert_eq!(dpc().current, 0);
    let fresh_end = write_ring(&mut rdram, &[word(FULL_SYNC, 0), 0]);
    run_task(M_GFXTASK, &ring_program(fresh_end));
    assert!(dp_pending());
    crate::teardown_and_reset_session();
}

#[test]
fn paced_rsp_cut_with_live_retirement_keeps_the_same_fetch_cursor() {
    use super::audio_priority_join::{
        register_gated_threaded_backend, start_gated_batch, wait_for_batch_body,
    };

    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    register_process_rdram(&mut rdram);
    let gate = register_gated_threaded_backend(rdram.len());
    let previous = start_gated_batch(&mut rdram, &gate, 1);
    crate::advance_virtual_time(previous.sp_done_at);
    gate.release.send(()).unwrap();
    wait_for_batch_body(&gate);
    assert!(async_lle_render_pending());

    let words = fill_load_and_copy_texrect_words();
    Bus::Xbus.write(&mut rdram, RING_BASE, &words);
    let end = RING_BASE + 4 * words.len() as u32;
    let mut program = paced_program(end - 8, end, mtc0(4, 9));
    // No conditional exit. Only the preceding batch can force pacing.
    program[10..].fill(0x0000_000d);
    start_task(M_GFXTASK, &program);
    gate.entered
        .recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    gate.release.send(()).unwrap();
    wait_for_batch_body(&gate);
    assert_eq!(with_suspended_rsp(|_, _, steps, _| steps), Some(65537));
    settle();
    assert_eq!(dpc().current, end);
    assert!(!lle_poll_pending());
    assert!(!async_lle_render_pending());
    crate::teardown_and_reset_session();
}

pub(super) fn register_threaded_session_backend_for_fills(rdram_len: usize) {
    let (mut backend, session) =
        fn64_render_wgpu::WgpuBackend::try_new().expect("WgpuBackend::try_new is infallible here");
    let _ = backend.create(&fn64_render::RenderConfig {
        width: FILL_TARGET_WIDTH,
        height: FILL_TARGET_HEIGHT,
        tv_type: fn64_runtime::TvType::default(),
    });
    set_threaded_render_backend(Box::new(backend), rdram_len);
    set_raw_dpc_session(session);
}

/// RSP program that publishes multiple disjoint RDRAM DPC runs `(start, end)` in
/// one graphics task so `dispatch_raw_dpc_task_batch_via_session` executes a
/// multi-member batch through the threaded worker and coalesced copyback path.
fn multi_run_rdram_program(runs: &[(u32, u32)]) -> Vec<u32> {
    let mut program = vec![addiu_zero(1, 1), mtc0(1, 11)];
    for &(start, end) in runs {
        program.extend([
            addiu_zero(2, start),
            mtc0(2, 8),
            addiu_zero(3, end),
            mtc0(3, 9),
        ]);
    }
    program.push(0x0000_000d);
    program
}

/// A multi-member threaded batch with a superseded full-target fill, a
/// textured rectangle, a partial-width aliased overwrite, and a final FullSync
/// must match the uninterrupted single-list picture bit-for-bit and raise DP
/// exactly once at retirement.
#[test]
fn multi_member_coalesced_batch_preserves_overwrite_alias_and_full_sync_order() {
    let member0 = whole_target_fill_words();
    let mut member1 = fill_load_and_copy_texrect_words();
    let after_load = member1.len() - 8;
    member1.splice(
        after_load..after_load,
        set_tile_size_words(7, 7 << 2, 7 << 2),
    );
    let mut member2 = partial_width_fill_words();
    member2.extend([word(FULL_SYNC, 0), 0]);

    let mut combined = Vec::new();
    combined.extend_from_slice(&member0);
    combined.extend_from_slice(&member1);
    combined.extend_from_slice(&member2);
    let expected = draw_in_parts(&combined, &[combined.len()]);
    assert_ne!(expected, expected_whole_target_image(0x0842_1085));
    crate::teardown_and_reset_session();

    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    register_threaded_session_backend_for_fills(rdram.len());
    register_process_rdram(&mut rdram);
    poison_fill_target(&mut rdram);

    let r0_start = 0x0800u32;
    let r0_end = r0_start + (member0.len() * 4) as u32;
    let r1_start = (r0_end + 0x40) & !7;
    let r1_end = r1_start + (member1.len() * 4) as u32;
    let r2_start = (r1_end + 0x40) & !7;
    let r2_end = r2_start + (member2.len() * 4) as u32;
    Bus::Rdram.write(&mut rdram, r0_start, &member0);
    Bus::Rdram.write(&mut rdram, r1_start, &member1);
    Bus::Rdram.write(&mut rdram, r2_start, &member2);

    let program = multi_run_rdram_program(&[(r0_start, r0_end), (r1_start, r1_end), (r2_start, r2_end)]);
    run_task(M_GFXTASK, &program);
    assert!(
        dp_pending(),
        "FullSync in the final batch member must raise DP"
    );
    let done = dpc();
    assert_eq!((done.current, done.end, done.status), (r2_end, r2_end, 0));
    assert_eq!(
        read_fill_target_logical(&rdram),
        expected,
        "coalesced multi-member copyback must match the uninterrupted draw bit-for-bit"
    );
    teardown();
}

/// A multi-member coalesced batch followed by FREEZE/release and a split
/// TextureRectangle keeps exact framebuffer contents and DP interrupt ordering.
#[test]
fn multi_member_batch_followed_by_freeze_release_and_split_texrect_stays_coherent() {
    let mut setup_and_texrect = fill_load_and_copy_texrect_words();
    let after_load = setup_and_texrect.len() - 8;
    setup_and_texrect.splice(
        after_load..after_load,
        set_tile_size_words(7, 7 << 2, 7 << 2),
    );
    let texrect_start_word = setup_and_texrect.len() - 4;
    let setup_prefix = setup_and_texrect[..texrect_start_word].to_vec();
    let mut texrect_with_sync = setup_and_texrect[texrect_start_word..].to_vec();
    texrect_with_sync.extend([word(FULL_SYNC, 0), 0]);

    let mut whole_words = whole_target_fill_words();
    whole_words.extend_from_slice(&setup_and_texrect);
    whole_words.extend([word(FULL_SYNC, 0), 0]);
    let expected = draw_in_parts(&whole_words, &[whole_words.len()]);
    crate::teardown_and_reset_session();

    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    register_threaded_session_backend_for_fills(rdram.len());
    register_process_rdram(&mut rdram);
    poison_fill_target(&mut rdram);

    let r0_start = 0x0800u32;
    let r0_end = r0_start + (whole_target_fill_words().len() * 4) as u32;
    let r1_start = (r0_end + 0x40) & !7;
    let r1_end = r1_start + (setup_prefix.len() * 4) as u32;
    Bus::Rdram.write(&mut rdram, r0_start, &whole_target_fill_words());
    Bus::Rdram.write(&mut rdram, r1_start, &setup_prefix);

    run_task(
        M_GFXTASK,
        &multi_run_rdram_program(&[(r0_start, r0_end), (r1_start, r1_end)]),
    );
    assert!(!dp_pending(), "setup batch has no FullSync");

    let split_base = 0x0c00u32;
    let split_end = split_base + (texrect_with_sync.len() * 4) as u32;
    Bus::Rdram.write(&mut rdram, split_base, &texrect_with_sync);
    dpc_write(DPC_START, split_base);
    dpc_write(DPC_END, split_base + 8);
    settle();
    assert_eq!(parked(), Some(split_base), "first half of TexRect must park");
    assert!(!dp_pending());

    dpc_write(DPC_STATUS, SET_FREEZE);
    dpc_write(DPC_END, split_end);
    assert_eq!(parked(), Some(split_base), "FREEZE holds the remaining half");
    assert!(!dp_pending());

    dpc_write(DPC_STATUS, CLR_FREEZE);
    settle();
    assert_eq!(parked(), None);
    assert!(dp_pending(), "released FullSync after split TexRect must raise DP");
    assert_eq!(
        read_fill_target_logical(&rdram),
        expected,
        "multi-member batch plus freeze/release split TexRect must match uninterrupted draw"
    );
    teardown();
}
