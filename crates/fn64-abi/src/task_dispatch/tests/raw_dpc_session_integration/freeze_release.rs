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

/// Start `program` as the guest does and run it to its SP completion.
fn run_task(task_type: u32, program: &[u32]) {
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
