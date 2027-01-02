//! A rejected session submission must release its fabric transaction before the
//! guest parks.
//!
//! Each rejection here runs on a guest coroutine. Parking resets that stack
//! without running destructors, so a rollback owned by a live
//! `LiveDpcTransaction` is lost if the fault parks below it. On the host
//! thread the same rejection returns normally and cannot show the leak.

use super::audio_priority_join::failing_batch_backend;
use super::*;

const DPC_START: u64 = 0xA410_0000;
const DPC_END: u64 = 0xA410_0004;
const DPC_STATUS: u64 = 0xA410_000C;
const SET_XBUS: u32 = 1 << 1;

fn register_process_rdram(rdram: &mut [u8]) {
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
    });
}

/// Run `body` as the only guest thread and return the fault it parked on.
fn guest_fault(body: impl FnOnce() + 'static) -> crate::GuestCrashReport {
    spawn_test_thread(1, 10, body);
    let report = crate::try_run_one_step().expect_err("the rejection must stop the guest");
    assert_eq!(report.location, None, "a typed fault, not a caught panic");
    assert_eq!(crate::session_crash(), Some(report.clone()));
    assert_eq!(
        crate::try_run_one_step(),
        Err(report.clone()),
        "a parked guest must not resume"
    );
    report
}

/// Park as `pi::mmio` and the LLE dispatch boundary do, once every frame that
/// owns a transaction has returned.
fn park_on_rejection(result: Result<(), crate::GuestCrashReport>) {
    if let Err(report) = result {
        crate::guest_crash::park_or_panic(report);
    }
}

fn assert_rolled_back(before: &fn64_runtime::DeviceSnapshot) {
    let after = crate::device_snapshot();
    assert!(
        after.pending_dpc.is_none() && after.dpc_status == before.dpc_status,
        "the fabric kept the rejected range: pending {:?}, DPC_STATUS {:#x}, was {:#x}",
        after.pending_dpc,
        after.dpc_status,
        before.dpc_status
    );
    assert_eq!(
        (after.dpc_start, after.dpc_current, after.dpc_end),
        (before.dpc_start, before.dpc_current, before.dpc_end)
    );
    assert!(crate::copy_rsp_rdp_observations().is_empty());
}

/// Let the guest write `DPC_START` and `DPC_END` itself. Returns the fault and
/// `DPC_STATUS` after it.
fn guest_submits(words: &[u32], xbus: bool) -> (crate::GuestCrashReport, u32) {
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    register_session_backend(rdram.len());
    register_process_rdram(&mut rdram);
    if xbus {
        with_host(|host| {
            host.device_fabric
                .rsp_memory_mut()
                .write_bytes(
                    fn64_runtime::RspMemAddr::from_parts(fn64_runtime::RspMemoryBank::Dmem, 0),
                    &words_to_be_bytes(words),
                )
                .unwrap();
        });
        assert!(crate::pi::write_live_device_mmio(DPC_STATUS, SET_XBUS));
    } else {
        let bytes = words_to_rdram_bytes(words);
        rdram[..bytes.len()].copy_from_slice(&bytes);
    }
    assert!(crate::pi::write_live_device_mmio(DPC_START, 0));
    let before = crate::device_snapshot();
    let end = (words.len() * 4) as u32;
    let report = guest_fault(move || {
        crate::pi::write_live_device_mmio(DPC_END, end);
    });
    assert_rolled_back(&before);
    let status = crate::device_snapshot().dpc_status;
    crate::teardown_and_reset_session();
    (report, status)
}

/// FillRectangle with no color image, the #1517 reproduction.
const TARGETLESS_FILL: [u32; 2] = [0xF600_4004, 0];

/// LoadTLUT with no texture image and no color image.
const TARGETLESS_LOAD_TLUT: [u32; 2] = [0x3000_0000, 0x0700_4000];

#[test]
fn a_rejected_fill_rolls_back_before_the_guest_parks() {
    let (report, status) = guest_submits(&TARGETLESS_FILL, false);
    assert_eq!(report.export, "plan_raw_dpc", "{report}");
    assert_eq!(status, 0x400);
}

#[test]
fn a_rejected_load_tlut_rolls_back_before_the_guest_parks() {
    let (report, status) = guest_submits(&TARGETLESS_LOAD_TLUT, false);
    assert_eq!(report.export, "plan_raw_dpc", "{report}");
    assert_eq!(status, 0x400);
}

#[test]
fn a_rejected_xbus_fill_rolls_back_before_the_guest_parks() {
    let (report, status) = guest_submits(&TARGETLESS_FILL, true);
    assert_eq!(report.export, "plan_raw_dpc", "{report}");
    assert_eq!(status, 0x401);
}

/// The whole commands before a cut one are dispatched under a shortened range.
/// Rejecting them must undo the END the guest wrote, not the shortened one.
#[test]
fn a_rejected_prefix_of_a_cut_range_rolls_back_the_written_end() {
    let words = [TARGETLESS_FILL[0], TARGETLESS_FILL[1], 0x2400_0000, 0];
    let (report, status) = guest_submits(&words, false);
    assert_eq!(report.export, "plan_raw_dpc", "{report}");
    assert_eq!(status, 0x400);
}

/// A FullSync that finds the DP completion slot taken is refused before the
/// backend is entered.
#[test]
fn a_full_sync_refused_by_a_busy_dp_rolls_back_before_the_guest_parks() {
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    register_session_backend(rdram.len());
    register_process_rdram(&mut rdram);
    let bytes = words_to_rdram_bytes(&one_load_block_then_full_sync_words());
    rdram[..bytes.len()].copy_from_slice(&bytes);
    assert!(crate::pi::write_live_device_mmio(DPC_START, 0));
    crate::pi::start_live_dp_full_sync().expect("the slot starts free");
    let before = crate::device_snapshot();
    let end = bytes.len() as u32;
    let report = guest_fault(move || {
        crate::pi::write_live_device_mmio(DPC_END, end);
    });
    assert_eq!(
        report.export, "try_dispatch_raw_dpc_via_session",
        "{report}"
    );
    assert!(report.message.contains("DP FullSync completion"));
    assert_rolled_back(&before);
    assert!(crate::device_snapshot().dp_busy, "the earlier sync survives");
    crate::teardown_and_reset_session();
}

/// The fabric and the capture type validate the same ranges, so no MMIO write
/// reaches this refusal. Hand the capture fewer words than its range holds.
#[test]
fn a_refused_capture_admission_rolls_back_before_the_guest_parks() {
    for source in [
        fn64_runtime::DpcSubmissionSource::Rdram,
        fn64_runtime::DpcSubmissionSource::Dmem,
    ] {
        crate::load_rom(Vec::new());
        let rdram = rdram_with_texture_source();
        register_session_backend(rdram.len());
        let before = crate::device_snapshot();
        let (words, export, submission) = match source {
            fn64_runtime::DpcSubmissionSource::Rdram => (
                vec![0; 2],
                "dispatch_raw_rdp",
                admit_dram_submission(0, 16),
            ),
            // An empty payload leaves the XBUS capture with no segment.
            fn64_runtime::DpcSubmissionSource::Dmem => (
                Vec::new(),
                "dispatch_raw_rdp_xbus",
                admit_dmem_submission(0, 16),
            ),
        };
        let report = guest_fault(move || {
            park_on_rejection(
                crate::task_dispatch::capture_admitted_dpc_words(submission, words).map(|_| ()),
            );
        });
        assert_eq!(report.export, export, "{report}");
        assert_rolled_back(&before);
        crate::teardown_and_reset_session();
    }
}

/// Dispatch one single-run task batch on a guest coroutine.
fn guest_batch_fault(rdram: &mut [u8], words: Vec<u32>) -> crate::GuestCrashReport {
    let ram = rdram.as_mut_ptr() as usize;
    guest_fault(move || {
        let mut scratch = vec![0u8; 0x100];
        let history =
            fn64_audio::rsp::runtime::RspMachine::new(&mut scratch).take_deferred_dpc_history();
        let end = 0x1000 + (words.len() * 4) as u32;
        let runs = coalesce_dp_submissions(vec![
            fn64_audio::rsp::runtime::RspDpSubmission::from_rdram_words(0x1000, end, words),
        ]);
        park_on_rejection(
            dispatch_raw_dpc_task_batch_via_session(ram as *mut u8, runs, &history, None)
                .map(|_| ()),
        );
    })
}

#[test]
fn a_task_batch_the_planner_rejects_leaves_no_transaction() {
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    register_session_backend(rdram.len());
    let before = crate::device_snapshot();
    let report = guest_batch_fault(&mut rdram, TARGETLESS_FILL.to_vec());
    assert_eq!(report.export, "plan_raw_dpc_task_batch", "{report}");
    assert_rolled_back(&before);
    crate::teardown_and_reset_session();
}

/// The first member is active in the fabric while the backend executes, so an
/// execution failure is the batch refusal that owns a live transaction.
#[test]
fn a_task_batch_the_backend_fails_rolls_back_before_the_guest_parks() {
    crate::load_rom(Vec::new());
    let mut rdram = rdram_with_texture_source();
    let (backend, session) =
        fn64_render_wgpu::WgpuBackend::try_new().expect("WgpuBackend::try_new is infallible here");
    set_render_backend(failing_batch_backend(backend), rdram.len());
    set_raw_dpc_session(session);
    let before = crate::device_snapshot();
    let report = guest_batch_fault(&mut rdram, one_load_block_words());
    assert_eq!(report.export, "execute_raw_dpc_task_batch", "{report}");
    assert!(report.message.contains("injected raw-DPC batch failure"));
    assert_rolled_back(&before);
    crate::teardown_and_reset_session();
}
