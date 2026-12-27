//! What each RDP retirement policy charges on the production dispatch path,
//! and that the cost shadow changes nothing a guest can see (#1142).
//!
//! Each case runs twice on the production dispatch path, first with the
//! shadow off and then with it on, and compares every step: the netplay
//! simulation digest, the scheduled device events, the DP interrupt and all
//! of RDRAM. The armed run must also have recorded the task, or the
//! comparison proves nothing.

use super::audio_priority_join::{
    device_now, dp_pending, register_gated_threaded_backend, start_gated_batch, write_imem_program,
    SP_MASTER_CYCLES, SP_RSP_CYCLES,
};
use super::*;
use crate::task_dispatch::rdp_cost_shadow::{arm_in_memory, end_session, tests::parse};
use crate::task_dispatch::rdp_work::{set_test_policy, TaskWork};
use fn64_render::RdpRetirementPolicyId::{self, CompatibilityV2, WorkV3};
use fn64_runtime::{
    bounded_input_loopback, ControllerPollOrdinal, ControllerPort, ControllerPortSet,
    NetplaySessionId,
};
use std::collections::HashMap;

const DPC_START: u64 = 0xffff_ffff_a410_0000;
const DPC_END: u64 = 0xffff_ffff_a410_0004;
const LIST: u32 = 0x1000;

#[derive(Debug, PartialEq, Eq)]
struct Step {
    now: u64,
    simulation: String,
    devices: String,
    dp_pending: bool,
    rdram: Vec<u8>,
}

fn step(rdram: &[u8]) -> Step {
    Step {
        now: device_now(),
        simulation: format!("{:?}", crate::simulation_state_digest().unwrap()),
        devices: with_host(|host| format!("{:?}", host.device_fabric.evidence_snapshot())),
        dp_pending: dp_pending(),
        rdram: rdram.to_vec(),
    }
}

type Case = fn(&mut Vec<u8>) -> Vec<Step>;
type Fields = HashMap<String, String>;

/// ABI state is thread-local, and only a fresh thread starts the executor and
/// device clocks together.
fn run(policy: RdpRetirementPolicyId, case: Case, shadowed: bool) -> (Vec<Step>, String) {
    std::thread::spawn(move || {
        set_test_policy(policy);
        let kept = shadowed.then(arm_in_memory);
        crate::load_rom(Vec::new());
        let mut rdram = rdram_with_texture_source();
        with_host(|host| {
            host.runtime_rdram = rdram.as_mut_ptr();
            host.runtime_rdram_len = rdram.len();
        });
        let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1]);
        let session = NetplaySessionId::from_bytes([0x42; 16]);
        let (_ingress, source) = bounded_input_loopback(
            session,
            ports,
            std::num::NonZeroUsize::new(2).unwrap(),
            ControllerPollOrdinal::ZERO,
        )
        .unwrap();
        let _input = crate::AuthoritativeControllerInput::install(
            Box::new(source),
            session,
            ports,
            ControllerPollOrdinal::ZERO,
        )
        .unwrap();
        let steps = case(&mut rdram);
        teardown();
        end_session();
        let text = kept.map_or_else(String::new, |kept| kept.borrow().clone());
        (steps, text)
    })
    .join()
    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// The one task's row and the summary, once both runs have matched.
fn unchanged_by_the_shadow(
    policy: RdpRetirementPolicyId,
    case: Case,
) -> (Vec<Step>, Fields, Fields) {
    let (plain, silent) = run(policy, case, false);
    let (shadowed, text) = run(policy, case, true);
    assert_eq!(silent, "");
    assert_eq!(plain.len(), shadowed.len());
    for (index, (plain, shadowed)) in plain.iter().zip(&shadowed).enumerate() {
        // Not assert_eq: a failure would print 16 MiB of RDRAM.
        assert_eq!(plain.now, shadowed.now, "step {index}");
        assert_eq!(plain.simulation, shadowed.simulation, "step {index}");
        assert_eq!(plain.devices, shadowed.devices, "step {index}");
        assert!(plain == shadowed, "step {index}");
    }
    let (mut rows, summary) = parse(&text);
    assert_eq!(rows.len(), 1, "{text}");
    (plain, rows.remove(0), summary)
}

fn assert_fields(fields: &Fields, expected: &[(&str, u64)]) {
    for (name, value) in expected {
        assert_eq!(fields[*name], value.to_string(), "{name}");
    }
}

/// Park the two-member batch, look at it, then let its deadline pass.
fn batch_until_its_deadline(rdram: &mut Vec<u8>, sp_rsp_cycles: u64) -> Vec<Step> {
    let gate = register_gated_threaded_backend(rdram.len());
    let mut steps = vec![step(rdram)];
    let parked = start_gated_batch(rdram, &gate, sp_rsp_cycles);
    steps.push(step(rdram));
    let release = gate.release.clone();
    crate::task_dispatch::set_before_blocking_render_join_hook(move || release.send(()).unwrap());
    for at in [parked.deadline - 1, parked.deadline] {
        crate::advance_virtual_time(at);
        steps.push(step(rdram));
    }
    let [.., before, after] = &steps[..] else {
        unreachable!()
    };
    assert!(!before.dp_pending && after.dp_pending);
    steps
}

/// Shorter than both costs of the batch.
const FIELD: u64 = 100;

fn batch_with_a_short_field(rdram: &mut Vec<u8>) -> Vec<Step> {
    with_host(|host| host.device_fabric.arm_vi(fn64_runtime::Cycles::new(FIELD))).unwrap();
    batch_until_its_deadline(rdram, 1)
}

/// Another graphics task collects the batch 1,000 cycles in.
fn batch_joined_early(rdram: &mut Vec<u8>) -> Vec<Step> {
    let gate = register_gated_threaded_backend(rdram.len());
    let mut steps = vec![step(rdram)];
    let parked = start_gated_batch(rdram, &gate, SP_RSP_CYCLES);
    crate::advance_virtual_time(parked.handoff_at + 1_000);
    steps.push(step(rdram));
    let release = gate.release.clone();
    crate::task_dispatch::set_before_blocking_render_join_hook(move || release.send(()).unwrap());
    crate::task_dispatch::join_async_lle_render_task(crate::RenderBatchJoinCause::LaterGraphics);
    steps.push(step(rdram));
    crate::advance_virtual_time(parked.handoff_at + 1_001);
    steps.push(step(rdram));
    if crate::task_dispatch::rdp_retirement_policy() == RdpRetirementPolicyId::ReleasedV4 {
        assert!(!dp_pending());
        crate::advance_virtual_time(parked.deadline - 1);
        assert!(!dp_pending());
        crate::advance_virtual_time(parked.deadline);
        assert!(dp_pending());
        steps.push(step(rdram));
    }
    steps
}

fn charge(steps: &[Step]) -> u64 {
    steps.last().unwrap().now - steps[0].now
}

/// Both members of [`start_gated_batch`]: 9 command words, two 16-byte loads
/// and their syncs, and a full sync. That is 9 + 2 * (8 + 4 + 8) + 32 = 81
/// RDP clocks.
const BATCH_COUNTS: [(&str, u64); 8] = [
    ("command_words", 9),
    ("loads", 2),
    ("load_bytes", 32),
    ("syncs", 2),
    ("full_syncs", 1),
    ("triangles", 0),
    ("unsized_commands", 0),
    ("work", 122),
];

#[test]
fn a_batch_the_rsp_outlasts_is_unchanged() {
    if !xbus_batch_requested() {
        return;
    }
    let (steps, row, summary) = unchanged_by_the_shadow(CompatibilityV2, |rdram| {
        batch_until_its_deadline(rdram, SP_RSP_CYCLES)
    });
    assert_eq!(charge(&steps), SP_MASTER_CYCLES + 1);
    assert_eq!(row["source"], "rsp");
    assert_eq!((&*row["join"], &*row["field"]), ("RdpDeadline", "-"));
    assert_fields(&row, &BATCH_COUNTS);
    assert_fields(
        &row,
        &[
            ("floor", SP_MASTER_CYCLES + 1),
            ("live_charge", SP_MASTER_CYCLES + 1),
            ("step1_charge", SP_MASTER_CYCLES + 1),
        ],
    );
    assert_fields(&summary, &[("work_rsp_bound", 1), ("live_rsp_bound", 1)]);
}

#[test]
fn a_batch_charged_by_its_estimate_is_unchanged() {
    if !xbus_batch_requested() {
        return;
    }
    let (steps, row, summary) =
        unchanged_by_the_shadow(CompatibilityV2, |rdram| batch_until_its_deadline(rdram, 1));
    let charge = charge(&steps);
    assert_fields(&row, &BATCH_COUNTS);
    assert_fields(
        &row,
        &[
            ("live_estimate", charge),
            ("live_charge", charge),
            ("step1_charge", 122),
        ],
    );
    assert_fields(&summary, &[("work_rsp_bound", 0), ("live_rsp_bound", 0)]);
}

#[test]
fn a_batch_capped_at_a_field_is_unchanged() {
    if !xbus_batch_requested() {
        return;
    }
    let (steps, row, summary) = unchanged_by_the_shadow(CompatibilityV2, batch_with_a_short_field);
    assert_eq!(charge(&steps), FIELD);
    assert_fields(&row, &BATCH_COUNTS);
    assert_fields(
        &row,
        &[
            ("field", FIELD),
            ("live_charge", FIELD),
            ("step1_charge", FIELD),
        ],
    );
    assert_fields(
        &summary,
        &[("live_estimate_over_field", 1), ("work_over_field", 1)],
    );
}

#[test]
fn a_batch_joined_by_later_graphics_is_unchanged() {
    if !xbus_batch_requested() {
        return;
    }
    let (steps, row, summary) = unchanged_by_the_shadow(CompatibilityV2, batch_joined_early);
    assert_eq!(charge(&steps), 1_001);
    assert_eq!(row["join"], "LaterGraphics");
    assert_fields(&row, &BATCH_COUNTS);
    // The row keeps the charge set at the hand-off, before the pull-in.
    assert_fields(&row, &[("live_charge", SP_MASTER_CYCLES + 1)]);
    assert_fields(&summary, &[("joins_before_deadline", 1)]);
}

/// Without a render worker the same task is drawn inside its dispatch, as one
/// batch or, with `FN64_RAW_DPC_TASK_BATCH=0`, stream by stream.
#[test]
fn a_task_drawn_during_its_dispatch_is_unchanged() {
    let (_, row, summary) = unchanged_by_the_shadow(CompatibilityV2, |rdram| {
        register_session_backend(rdram.len());
        let mut steps = vec![step(rdram)];
        let members = [
            one_load_block_words(),
            one_load_block_then_full_sync_words(),
        ];
        with_host(|host| {
            let memory = host.device_fabric.rsp_memory_mut();
            let mut program = vec![addiu_zero(3, 0b10), mtc0(3, 11)];
            for (start, words) in [0x100u16, 0x200].into_iter().zip(&members) {
                let bytes = words_to_be_bytes(words);
                memory
                    .write_bytes(
                        fn64_runtime::RspMemAddr::from_parts(
                            fn64_runtime::RspMemoryBank::Dmem,
                            start,
                        ),
                        &bytes,
                    )
                    .unwrap();
                let end = u32::from(start) + bytes.len() as u32;
                program.extend([
                    addiu_zero(2, u32::from(start)),
                    mtc0(2, 8),
                    addiu_zero(4, end),
                    mtc0(4, 9),
                ]);
            }
            program.push(0x0000_000d);
            write_imem_program(memory, &program);
        });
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
        crate::pi::start_live_rcp_task_with_latency(
            rcp_completion_plan(result.dp_full_sync, "cost shadow"),
            SP_RSP_CYCLES,
        )
        .unwrap();
        retire_rsp_task_lineage_after_synchronous_result(task, "cost shadow");
        steps.push(step(rdram));
        let sp_done = steps[0].now + SP_MASTER_CYCLES;
        for at in [sp_done, sp_done + 1] {
            crate::advance_virtual_time(at);
            steps.push(step(rdram));
        }
        assert!(!steps[2].dp_pending && steps[3].dp_pending);
        steps
    });
    assert_eq!(row["source"], "rsp_sync");
    assert_eq!((&*row["live_charge"], &*row["join"]), ("-", "-"));
    assert_fields(&row, &BATCH_COUNTS);
    assert_fields(&summary, &[("tasks_rsp_sync", 1), ("tasks_with_field", 0)]);
}

/// The guest's own register writes start the list, and its DP interrupt still
/// follows one cycle later whatever the shadow makes of the fill.
#[test]
fn a_list_started_by_the_cpu_is_unchanged() {
    let (steps, row, summary) = unchanged_by_the_shadow(CompatibilityV2, |rdram| {
        register_session_backend_for_fills(rdram.len());
        poison_fill_target(rdram);
        // The walker sizes nothing before the list sets its scissor.
        let scissor = (FILL_TARGET_WIDTH * 4) << 12 | FILL_TARGET_HEIGHT * 4;
        let mut words = vec![word(0x2d, 0), scissor];
        words.extend(whole_target_fill_words());
        words.extend([word(FULL_SYNC, 0), 0]);
        let bytes = words_to_be_bytes(&words);
        fn64_runtime::RdramViewMut::from_storage(rdram)
            .write_logical_bytes(RdramAddr::from_offset(LIST), &bytes);
        let mut steps = vec![step(rdram)];
        assert!(crate::pi::write_live_device_mmio(DPC_START, LIST));
        assert!(crate::pi::write_live_device_mmio(
            DPC_END,
            LIST + bytes.len() as u32
        ));
        steps.push(step(rdram));
        crate::advance_virtual_time(steps[0].now + 1);
        steps.push(step(rdram));
        assert!(!steps[1].dp_pending && steps[2].dp_pending);
        steps
    });
    assert!(steps[0].rdram != steps[2].rdram, "the fill must land");
    assert_eq!(row["source"], "cpu");
    let rows = u64::from(FILL_TARGET_HEIGHT);
    let pixels = u64::from(FILL_TARGET_WIDTH) * rows;
    assert_fields(
        &row,
        &[
            ("command_words", 6),
            ("rectangles", 1),
            ("rows", rows),
            ("fill_pixels", pixels),
            ("fill_clocks", pixels.div_ceil(4)),
            ("full_syncs", 1),
        ],
    );
    assert_fields(&summary, &[("tasks_cpu", 1)]);
}

#[test]
fn the_work_policy_charges_the_work_between_the_rsp_and_one_field() {
    if !xbus_batch_requested() {
        return;
    }
    let cases: [(Case, u64); 4] = [
        (|rdram| batch_until_its_deadline(rdram, 1), 122),
        (
            |rdram| batch_until_its_deadline(rdram, SP_RSP_CYCLES),
            SP_MASTER_CYCLES + 1,
        ),
        (batch_with_a_short_field, FIELD),
        (batch_joined_early, 1_001),
    ];
    for (case, expected) in cases {
        let (steps, row, _) = unchanged_by_the_shadow(WorkV3, case);
        assert_eq!(charge(&steps), expected);
        assert_fields(&row, &BATCH_COUNTS);
        assert_fields(&row, &[("live_estimate", 122)]);
        assert_eq!(row["live_charge"], row["step1_charge"]);
    }
}

/// A peer that would price the next list differently must not look the same.
#[test]
fn the_digest_binds_the_drawing_state_only_where_it_is_charged() {
    for policy in [CompatibilityV2, WorkV3] {
        let (steps, _) = run(
            policy,
            |rdram| {
                let before = step(rdram);
                if let Some(mut task) = TaskWork::begin() {
                    task.count(&[word(0x2d, 0), 1280 << 12 | 960]);
                }
                vec![before, step(rdram)]
            },
            true,
        );
        assert_eq!(steps[0].devices, steps[1].devices);
        assert_eq!(
            steps[0].simulation == steps[1].simulation,
            policy == CompatibilityV2
        );
    }
}

#[test]
fn hw1_released_policy_prices_first_end_and_overlaps_second_end() {
    if !xbus_batch_requested() {
        return;
    }
    let (steps, row, _) =
        unchanged_by_the_shadow(RdpRetirementPolicyId::ReleasedV4, batch_with_a_short_field);
    // Two MTC0 transfer hazards delay the first END until clock 8. The second arrives while the first load
    // is running. The 81 work clocks therefore retire at ceil(89 * 3/2).
    assert_eq!(charge(&steps), 134);
    assert_fields(&row, &[("work", 122), ("live_estimate", 134)]);
}

#[test]
fn hw1_dependency_join_preserves_the_released_deadline() {
    if !xbus_batch_requested() {
        return;
    }
    let (steps, row, _) =
        unchanged_by_the_shadow(RdpRetirementPolicyId::ReleasedV4, batch_joined_early);
    assert_eq!(charge(&steps), SP_MASTER_CYCLES + 1);
    assert_eq!(row["join"], "LaterGraphics");
}
