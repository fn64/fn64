//! #1089/#982: a raw graphics kick runs whole, so its microcode cannot see a
//! yield request that comes later. The kick finishes early instead.
use super::*;
use fn64_runtime::{SpHaltWait, SpYieldResponse, M_AUDTASK, M_GFXTASK, SP_CLR_YIELD, SP_SET_YIELD};

const SP_STATUS: u64 = 0xffff_ffff_a404_0010;
const CLR_HALT: u32 = 1;
const READ_STATUS: u32 = 0x4010_2000; // mfc0 s0, SP_STATUS
const NOP: u32 = 0;
const DELAY: u64 = 6_144;

/// Count down for `passes`. `look` runs in every one. The store makes it work, not
/// a wait (`counted_wait.rs`).
const fn program(passes: u32, look: u32) -> [u32; 7] {
    [
        0x2411_0000 | passes, // addiu s1, zero, passes
        look,
        0xac11_0000, // sw s1, 0(zero)
        0x2631_ffff, // addiu s1, s1, -1
        0x1e20_fffc, // bgtz s1, -4
        NOP,
        0x0000_000d,
    ]
}

fn write_status(command: u32) {
    assert!(crate::pi::write_live_device_mmio(SP_STATUS, command));
}

fn boot() -> Vec<u8> {
    let mut rdram = vec![0u8; 0x1000];
    crate::load_rom(Vec::new());
    crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
    rdram
}

/// What a guest's own kernel does to start a task: load it, drop the signals of the
/// last one and clear HALT.
fn kick(task_type: u32, program: &[u32]) {
    use fn64_runtime::{RspMemAddr, RspMemoryBank::{Dmem, Imem}};
    let bytes: Vec<u8> = program.iter().copied().flat_map(u32::to_be_bytes).collect();
    with_host(|host| {
        let memory = host.device_fabric.rsp_memory_mut();
        memory.write_bytes(RspMemAddr::from_parts(Imem, 0), &bytes).unwrap();
        memory.write_bytes(RspMemAddr::from_parts(Dmem, 0xfc0), &task_type.to_be_bytes()).unwrap();
    });
    crate::pi::set_live_sp_pc(0);
    write_status(CLR_HALT | SP_CLR_YIELD);
}

fn answer() -> SpYieldResponse {
    with_host(|host| host.device_fabric.evidence_snapshot().sp_yield_response)
}

fn ends_at() -> u64 {
    match crate::pi::live_sp_halt_wait() {
        SpHaltWait::CompletesAt(at) => at.get(),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_whole_run_that_read_the_status_finishes_soon_after_a_yield_request() {
    let _rdram = boot();
    kick(M_GFXTASK, &program(30_000, READ_STATUS));
    let delay_cycles = fn64_runtime::Cycles::new(DELAY);
    assert_eq!(answer(), SpYieldResponse::FinishEarly { delay_cycles });
    assert!(ends_at() > 100_000);
    crate::advance_virtual_time(20_000);
    write_status(SP_SET_YIELD);
    assert_eq!(ends_at(), 20_000 + DELAY);
    crate::advance_virtual_time(20_000 + DELAY);
    assert_eq!(crate::pi::live_sp_halt_wait(), SpHaltWait::Halted);
    assert_eq!(crate::pi::live_sp_status() & fn64_runtime::SP_STATUS_YIELDED, 0);
    assert_eq!(answer(), SpYieldResponse::RunsToCompletion);
}

#[test]
fn a_run_that_could_not_see_the_request_or_still_can_keeps_its_end() {
    // It never reads the status, so it could not yield on a console either.
    let _rdram = boot();
    kick(M_GFXTASK, &program(30_000, NOP));
    let end = ends_at();
    crate::advance_virtual_time(20_000);
    write_status(SP_SET_YIELD);
    assert_eq!((answer(), ends_at()), (SpYieldResponse::RunsToCompletion, end));

    // Audio is paced, also when one slice is enough for all of it.
    let _rdram = boot();
    kick(M_AUDTASK, &program(800, READ_STATUS));
    let end = ends_at();
    assert!(end > DELAY + 1, "too short to tell");
    write_status(SP_SET_YIELD);
    assert_eq!((answer(), ends_at()), (SpYieldResponse::RunsToCompletion, end));

    let _rdram = boot();
    kick(M_AUDTASK, &program(30_000, READ_STATUS));
    write_status(SP_SET_YIELD);
    assert_eq!(answer(), SpYieldResponse::RunsToCompletion);
    assert_eq!(crate::pi::live_sp_halt_wait(), SpHaltWait::RunningUnscheduled);
    abandon_lle_poll();
}

/// The deadlock of `ddafa01182ae` and `12cd9cde3c40` in miniature. The guest's
/// scheduler starts the next graphics task as soon as the SP is free and asks a
/// running one to yield when audio wants the SP. Its audio thread makes buffers
/// until the AI is full, and only then reads the ticks its main thread sends once a
/// field. The main thread stops for good when ten are waiting.
mod starvation {
    use super::*;

    const AI: u64 = 0xffff_ffff_a450_0000;
    /// Sixteen samples at 22,047 Hz.
    const BUFFER_BYTES: u32 = 0x40;
    const FIELD: u64 = 68_000;
    const FIELDS: u64 = 40;
    const STEP: u64 = 500;
    const TICK_QUEUE: u32 = 10;

    #[derive(Clone, Copy, PartialEq)]
    enum Task {
        Graphics,
        Audio,
    }

    #[derive(Debug, PartialEq)]
    struct Outcome {
        blocked_at_field: Option<u64>,
        first_full_field: Option<u64>,
        buffers: u64,
    }

    fn ai_full() -> bool {
        let status = crate::pi::read_live_device_mmio(AI + 0x0c).unwrap();
        status & fn64_runtime::AI_STATUS_FULL != 0
    }

    fn play(graphics: &[u32]) -> Outcome {
        let _rdram = boot();
        for (register, value) in [(0x08, 1), (0x10, 2_207), (0x14, 15)] {
            assert!(crate::pi::write_live_device_mmio(AI + register, value));
        }
        let audio = program(500, READ_STATUS);
        let start = |task| {
            match task {
                Task::Graphics => kick(M_GFXTASK, graphics),
                Task::Audio => kick(M_AUDTASK, &audio),
            }
            task
        };
        let mut running = start(Task::Graphics);
        assert!(ends_at() >= 3 * FIELD, "a graphics task takes three fields");
        let mut outcome = Outcome { blocked_at_field: None, first_full_field: None, buffers: 0 };
        let (mut ticks, mut wants_audio, mut asked) = (0, false, false);
        for now in (STEP..=FIELDS * FIELD).step_by(STEP as usize) {
            crate::advance_virtual_time(now);
            let field = now / FIELD;
            if now % FIELD == 0 {
                if ticks == TICK_QUEUE {
                    outcome.blocked_at_field = Some(field);
                    return outcome;
                }
                ticks += 1;
            }
            if crate::pi::live_sp_halt_wait() == SpHaltWait::Halted {
                if running == Task::Audio {
                    assert!(crate::pi::write_live_device_mmio(AI, 0x100));
                    assert!(crate::pi::write_live_device_mmio(AI + 0x04, BUFFER_BYTES));
                    outcome.buffers += 1;
                    wants_audio = false;
                }
                asked = false;
                // Audio comes first, but its thread has to run to ask for more.
                running = start(if wants_audio { Task::Audio } else { Task::Graphics });
            }
            if !wants_audio && running == Task::Graphics {
                if ai_full() {
                    outcome.first_full_field.get_or_insert(field);
                    ticks = 0;
                } else {
                    wants_audio = true;
                }
            }
            if wants_audio && running == Task::Graphics && !asked {
                write_status(SP_SET_YIELD);
                asked = true;
            }
        }
        outcome
    }

    #[test]
    fn audio_fills_between_long_graphics_tasks() {
        let fed = play(&program(24_000, READ_STATUS));
        assert_eq!(fed.blocked_at_field, None, "{fed:?}");
        assert!(fed.first_full_field.is_some_and(|field| field <= 1), "{fed:?}");
        assert!(fed.buffers >= FIELDS, "one buffer plays for one field: {fed:?}");
    }

    /// The same guest with graphics that never look at the status: the model of every
    /// raw graphics task before #1089, and still right for this one.
    #[test]
    fn control_a_graphics_task_that_cannot_yield_starves_the_audio() {
        let starved = play(&program(24_000, NOP));
        assert_eq!(starved.first_full_field, None, "{starved:?}");
        assert_eq!(starved.blocked_at_field, Some(u64::from(TICK_QUEUE) + 1), "{starved:?}");
        assert!(starved.buffers <= 4, "{starved:?}");
    }
}
