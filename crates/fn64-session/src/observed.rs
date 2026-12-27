//! Session-level lifecycle helpers for Source 5 (`PlayObserved`) runtime
//! observation and safe clean-exit flushing into a ROM's private `observed/`
//! directory.

use std::path::Path;

use fn64_cpu_runtime::ObservedPlanLimits;
use fn64_discover_core::observed_store::{
    read_observed_plan, write_observed_snapshot, ObservedStoreError,
};

/// Result of flushing a live play session's runtime-observed dynamic-fallback
/// pages to `<store_dir>/{index.json,plan.json,pages/*.bin}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedFlushReport {
    /// Previously verified non-empty `plan_sha256` on disk, if any.
    pub previous_plan_sha256: Option<String>,
    /// Newly written `plan_sha256` (may correspond to an empty plan when every
    /// observed page was below the hotness threshold).
    pub new_plan_sha256: String,
    /// Number of hot direct-mapped pages selected into `plan.json`.
    pub pages_in_plan: usize,
    /// True iff `pages_in_plan > 0` and the selected plan digest changed from
    /// the previously persisted non-empty plan (so a background
    /// `RefreshObserved` upgrade build is warranted).
    pub plan_changed: bool,
}

/// Reset any prior thread-local observations and start recording dynamic
/// fallback code pages on the current emulation thread.
pub fn enable_observed_code_recording() {
    fn64_abi::recompiled::reset_observed_code_recorder();
    fn64_abi::recompiled::set_observed_code_recording_enabled(true);
}

/// Disable recording and clear the thread-local observer without touching disk.
/// Called on crashes, panic unwinds, and non-attended sessions so stale TLS
/// state never leaks into a later session.
pub fn disable_observed_code_recording() {
    fn64_abi::recompiled::set_observed_code_recording_enabled(false);
    fn64_abi::recompiled::reset_observed_code_recorder();
}

/// Disable recording, drain the current emulation thread's observed snapshot,
/// and atomically merge/persist it into `store_dir`.
///
/// Returns `Ok(None)` without touching disk when the session executed zero
/// observed dynamic pages (e.g. a 100%-native session).
pub fn flush_observed_code_to_store(
    store_dir: &Path,
    rom_sha256: &str,
) -> Result<Option<ObservedFlushReport>, ObservedStoreError> {
    fn64_abi::recompiled::set_observed_code_recording_enabled(false);
    let snapshot = fn64_abi::recompiled::take_observed_code();
    if snapshot.pages.is_empty() && snapshot.volatile_va_pages.is_empty() {
        return Ok(None);
    }

    let previous_plan_sha256 = read_observed_plan(store_dir, rom_sha256)
        .ok()
        .filter(|plan| !plan.pages.is_empty())
        .map(|plan| plan.plan_sha256);

    let plan = write_observed_snapshot(
        store_dir,
        rom_sha256,
        &snapshot,
        ObservedPlanLimits::default(),
    )?;

    let pages_in_plan = plan.pages.len();
    let new_effective = (pages_in_plan > 0).then(|| plan.plan_sha256.clone());
    let plan_changed = new_effective.is_some() && new_effective != previous_plan_sha256;

    Ok(Some(ObservedFlushReport {
        previous_plan_sha256,
        new_plan_sha256: plan.plan_sha256,
        pages_in_plan,
        plan_changed,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::on_session_thread;
    use crate::synthetic_kernel::synthetic_kernel;
    use crate::StartOptions;
    use fn64_abi::recompiled::{
        is_observed_code_recording_enabled, snapshot_observed_code,
    };
    use fn64_discover_core::observed_store::load_observed_plan_and_blobs;
    use std::time::Instant;

    fn boot_synthetic_kernel() -> String {
        use fn64_render::RenderBackend as _;
        let prepared = synthetic_kernel();
        let rom_sha = hex_sha256(&prepared.sha256);
        let tv_type = prepared.tv_type();
        let save_type = prepared.inferred_save_type();
        let installed = prepared.install();
        crate::configure_interactive_observation();
        fn64_abi::set_audio_task_lle_accuracy();
        match save_type {
            Some(ty) => fn64_abi::set_save(Box::new(
                fn64_runtime::InMemorySaveStorage::for_device(ty),
            )),
            None => fn64_abi::configure_no_cartridge_save(),
        }
        installed.bind_flash_handle();
        let config = fn64_render::RenderConfig::for_tv(320, 240, tv_type);
        let mut backend = fn64_render_reference::ReferenceBackend::new()
            .with_f3dex2()
            .with_clear_color([0, 0, 0, 255]);
        backend.create(&config).expect("create reference renderer");
        fn64_abi::set_render_backend(Box::new(backend), crate::GUEST_RDRAM_LEN);
        installed.start(StartOptions::default()).expect("start");
        rom_sha
    }

    fn pump_vi_fields(fields: u64) {
        let target_vi = fn64_abi::device_trace_summary().vi_interrupts + fields;
        // Safety bound against any runaway synthetic stall.
        let mut steps = 0u64;
        while fn64_abi::device_trace_summary().vi_interrupts < target_vi {
            if !fn64_abi::run_one_step() {
                let next = fn64_abi::next_device_deadline()
                    .expect("synthetic kernel keeps VI/AI/PI/SP/DP timers active");
                fn64_abi::advance_virtual_time(next);
            }
            steps += 1;
            assert!(
                steps < 50_000_000,
                "synthetic kernel stalled before {fields} VI fields"
            );
        }
    }

    fn hex_sha256(bytes: &[u8; 32]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn empty_session_flush_is_noop_and_disable_clears_recorder() {
        on_session_thread(|| {
            let dir = tempfile::tempdir().unwrap();
            let store = dir.path().join("observed");
            let rom_sha = "a".repeat(64);
            enable_observed_code_recording();
            assert!(is_observed_code_recording_enabled());
            let report = flush_observed_code_to_store(&store, &rom_sha).unwrap();
            assert_eq!(report, None);
            assert!(!is_observed_code_recording_enabled());
            assert!(!store.exists(), "empty flush must not create observed/ dir");

            enable_observed_code_recording();
            disable_observed_code_recording();
            assert!(!is_observed_code_recording_enabled());
            assert!(snapshot_observed_code().pages.is_empty());
        });
    }

    #[test]
    fn live_synthetic_session_flushes_observed_plan_and_detects_steady_state() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("observed");
        let store_for_s1 = store.clone();
        let store_for_s2 = store.clone();

        // Session 1: boot synthetic kernel dynamically, run 10 VI fields, flush.
        let (rom_sha, report_1) = on_session_thread(move || {
            let rom_sha = boot_synthetic_kernel();
            enable_observed_code_recording();
            pump_vi_fields(10);
            let report = flush_observed_code_to_store(&store_for_s1, &rom_sha)
                .unwrap()
                .expect("dynamic synthetic kernel executes hot pages");
            (rom_sha, report)
        });

        assert!(report_1.pages_in_plan >= 1);
        assert!(report_1.plan_changed, "first flush must report plan_changed=true");
        assert_eq!(report_1.previous_plan_sha256, None);

        let loaded = load_observed_plan_and_blobs(&store, &rom_sha, None).unwrap();
        assert_eq!(loaded.plan.plan_sha256, report_1.new_plan_sha256);
        assert_eq!(loaded.missing_or_corrupt_blobs, 0);
        assert_eq!(loaded.page_bytes.len(), loaded.plan.pages.len());

        // Session 2: identical pages execute -> plan digest stays identical (plan_changed=false).
        let rom_sha_s2 = rom_sha.clone();
        let report_2 = on_session_thread(move || {
            let _ = boot_synthetic_kernel();
            enable_observed_code_recording();
            pump_vi_fields(10);
            flush_observed_code_to_store(&store_for_s2, &rom_sha_s2)
                .unwrap()
                .expect("second session still observes dynamic pages")
        });

        assert_eq!(report_2.new_plan_sha256, report_1.new_plan_sha256);
        assert_eq!(report_2.previous_plan_sha256, Some(report_1.new_plan_sha256));
        assert!(
            !report_2.plan_changed,
            "re-observing the same selected page set must not bust the cache"
        );
    }

    /// Opus R1 N6: 180-field interleaved recorder ON vs OFF overhead benchmark
    /// on the clean-room synthetic kernel. Run with `--release -- --ignored --nocapture`.
    #[test]
    #[ignore = "180-field release benchmark for Source 5 recorder overhead (Opus R1 N6)"]
    fn bench_180_field_recorder_overhead() {
        use sha2::{Digest, Sha256};

        const FIELDS: u64 = 180;
        const PAIRS: usize = 3;

        let run_once = |observe: bool| -> (f64, u64, u64, [u8; 32], usize, u64) {
            on_session_thread(move || {
                let _ = boot_synthetic_kernel();
                if observe {
                    enable_observed_code_recording();
                } else {
                    disable_observed_code_recording();
                }
                let start = Instant::now();
                pump_vi_fields(FIELDS);
                let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
                let sim_time = fn64_abi::sim_time();
                let vi_irqs = fn64_abi::device_trace_summary().vi_interrupts;
                let mut rdram_bytes = Vec::new();
                fn64_abi::with_registered_physical_rdram_read(|rdram| {
                    rdram.copy_storage_range(0, rdram.len(), &mut rdram_bytes);
                })
                .expect("live RDRAM");
                let rdram_hash: [u8; 32] = Sha256::digest(&rdram_bytes).into();
                let (pages, dyn_instrs) = if observe {
                    fn64_abi::recompiled::set_observed_code_recording_enabled(false);
                    let snap = fn64_abi::recompiled::take_observed_code();
                    (snap.pages.len(), snap.total_dynamic_instructions)
                } else {
                    (0, 0)
                };
                (elapsed_ms, sim_time, vi_irqs, rdram_hash, pages, dyn_instrs)
            })
        };

        // Warmup 1 short pair (not counted) to stabilize host caches/frequency.
        let _ = run_once(false);
        let _ = run_once(true);

        let mut off_ms = Vec::with_capacity(PAIRS);
        let mut on_ms = Vec::with_capacity(PAIRS);
        let mut ref_state: Option<(u64, u64, [u8; 32])> = None;
        let mut observed_pages = 0usize;
        let mut observed_instrs = 0u64;

        for pair in 0..PAIRS {
            let (ms_off, sim_off, vi_off, hash_off, _, _) = run_once(false);
            let (ms_on, sim_on, vi_on, hash_on, pages, instrs) = run_once(true);
            assert_eq!(
                (sim_on, vi_on, hash_on),
                (sim_off, vi_off, hash_off),
                "pair {pair}: recorder ON must match OFF bit-for-bit over {FIELDS} fields"
            );
            if let Some(expected) = ref_state {
                assert_eq!((sim_off, vi_off, hash_off), expected);
            } else {
                ref_state = Some((sim_off, vi_off, hash_off));
            }
            observed_pages = pages;
            observed_instrs = instrs;
            off_ms.push(ms_off);
            on_ms.push(ms_on);
            println!(
                "[bench-180-field] pair={pair} off_ms={ms_off:.3} ({:.4} ms/field) on_ms={ms_on:.3} ({:.4} ms/field) delta_pct={:+.3}%",
                ms_off / FIELDS as f64,
                ms_on / FIELDS as f64,
                (ms_on - ms_off) / ms_off * 100.0
            );
        }

        off_ms.sort_by(f64::total_cmp);
        on_ms.sort_by(f64::total_cmp);
        let med_off = off_ms[PAIRS / 2];
        let med_on = on_ms[PAIRS / 2];
        let delta_pct = (med_on - med_off) / med_off * 100.0;
        println!(
            "[bench-180-field] SUMMARY fields={FIELDS} pairs={PAIRS} median_off_ms={med_off:.3} ({:.4} ms/field) median_on_ms={med_on:.3} ({:.4} ms/field) delta_pct={delta_pct:+.3}% observed_pages={observed_pages} observed_instrs={observed_instrs}",
            med_off / FIELDS as f64,
            med_on / FIELDS as f64,
        );
    }
}
