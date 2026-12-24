use super::*;

const STALL: u64 = 30_000_000;

fn pump(i: u64) -> Row {
    Row {
        end_ns: i * 16_000_000,
        gap_slots: Some(0),
        budget_ns: 16_000_000,
        wall_ns: 1_000_000,
        cpu_ns: Some(1_000_000),
        ..Row::default()
    }
}

#[test]
fn planted_stalls_and_ambiguous_work() {
    let base = Row {
        wall_ns: STALL,
        cpu_ns: Some(STALL),
        ..pump(2)
    };
    let mut rec = Recorder::new(ExecutionLane::NativeOverlays, None);
    for (row, cause) in [
        (
            Row {
                guest_ns: STALL,
                ..base
            },
            Cause::Guest,
        ),
        (
            Row {
                sound_ns: STALL,
                ..base
            },
            Cause::Sound,
        ),
        (
            Row {
                drawing_wait_ns: STALL,
                cpu_ns: Some(0),
                ..base
            },
            Cause::DrawingWait,
        ),
        (
            Row {
                other_ns: STALL,
                ..base
            },
            Cause::Other,
        ),
        (
            Row {
                guest_ns: STALL,
                translation_ns: STALL,
                new_blocks: 1,
                ..base
            },
            Cause::FirstVisit,
        ),
        (
            Row {
                other_ns: STALL,
                pipeline_ns: STALL,
                pipelines: 1,
                ..base
            },
            Cause::FirstVisit,
        ),
        (
            Row {
                guest_ns: STALL,
                cpu_ns: Some(0),
                ..base
            },
            Cause::OffCpu,
        ),
        (
            Row {
                guest_ns: STALL,
                pipelines: 1,
                new_blocks: 1,
                thermal: Thermal::Critical,
                build_running: true,
                ..base
            },
            Cause::Guest,
        ),
        (
            Row {
                guest_ns: STALL / 2,
                sound_ns: STALL / 2,
                ..base
            },
            Cause::Unknown,
        ),
    ] {
        rec.record(row);
        assert_eq!(rec.recent.back().unwrap().late_cause, Some(cause));
    }
    assert_eq!(rec.late.iter().sum::<u64>(), 9);
    assert_eq!(
        Row {
            budget_ns: STALL,
            ..base
        }
        .classify(),
        None
    );
}

#[test]
fn audio_only_gap_keeps_context_across_wrap_and_long_quiet_tail() {
    let mut rec = Recorder::new(ExecutionLane::Dynamic, None);
    let before = (rec.recent.capacity(), rec.incidents.capacity());
    for i in 1..2000 {
        let gap_slots = if i == 600 || i == 700 { 48 } else { 0 };
        rec.record(Row {
            gap_slots: Some(gap_slots),
            ..pump(i)
        });
    }
    assert_eq!(rec.gap_pumps, 2);
    assert_eq!(rec.worst.gap_slots, Some(48));
    assert_eq!(rec.late.iter().sum::<u64>(), 0);
    assert_eq!(rec.incidents.front().unwrap().pump, 475);
    assert_eq!(rec.incidents.back().unwrap().pump, 825);
    assert_eq!(rec.incidents.len(), 351);
    assert_eq!(rec.incidents[125].gap_cause, Some(GapCause::Underrun));
    for i in 2000..5000 {
        rec.record(Row {
            gap_slots: Some(48),
            contention_slots: Some(48),
            ..pump(i)
        });
    }
    assert_eq!(
        rec.incidents.back().unwrap().gap_cause,
        Some(GapCause::Contention)
    );
    assert_eq!(rec.incidents.len(), RETAINED);
    assert!(rec.overwritten > 0);
    assert_eq!(before, (rec.recent.capacity(), rec.incidents.capacity()));
}

#[test]
fn exports_only_whitelisted_fields_and_session_totals() {
    let mut rec = Recorder::new(ExecutionLane::NativeOverlays, None);
    let id = crate::game_identity::GameIdentity::from_manifest_title_and_sha(
        "sensitive",
        &"ab".repeat(32),
    )
    .unwrap();
    let mut video = crate::video_config::VideoConfig::default();
    video.rom_sha = Some("/private/sensitive".to_owned());
    for i in 1..800 {
        let row = match i {
            2 | 30 => Row {
                wall_ns: STALL,
                sound_ns: STALL,
                cpu_ns: None,
                ..pump(i)
            },
            700 => Row {
                wall_ns: STALL + 1,
                guest_ns: STALL + 1,
                cpu_ns: None,
                gap_slots: Some(80),
                ..pump(i)
            },
            _ => pump(i),
        };
        rec.record(Row {
            guest_cycle: Some(i * (fn64_runtime::CPU_CLOCK_HZ as u64) * 16 / 1000),
            ..row
        });
    }
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("sensitive.json");
    rec.save(&output, &id, "wgpu", true, &video).unwrap();
    let raw = std::fs::read_to_string(&output).unwrap();
    assert!(!raw.contains("sensitive") && !raw.contains('/') && !raw.contains(&"ab".repeat(7)));
    let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(json["schema"], "fn64.performance.v1");
    assert_eq!(json["game"], "abababababab");
    assert_eq!(json["engine"], "native");
    assert_eq!(json["execution_lane"], "native-overlays");
    assert_eq!(
        json["progress"]["slowest_second"]["outside_native_share"],
        "unknown"
    );
    assert_eq!(json["display_time"], "unknown");
    assert_eq!(json["playback_speed"], "unknown");
    assert!(json["recent"][0]["correction_ppm"].is_null());
    assert_eq!(json["late_by_cause"]["unknown"], 3);
    assert_eq!(json["worst_second"]["excess_ns"], 28_000_000);
    assert_eq!(json["slowest_pump"]["pump"], 700);
    assert_eq!(json["gap_slots"], 80);
    assert_eq!(json["slowest_pump"]["gap_cause"], "underrun");
    for i in 1..=2 {
        let saved = rec.save(&output, &id, "wgpu", true, &video).unwrap();
        assert_eq!(saved, temp.path().join(format!("sensitive-{i}.json")));
        assert_eq!(std::fs::read_to_string(saved).unwrap(), raw);
    }
    assert_eq!(std::fs::read_to_string(&output).unwrap(), raw);
    assert!(!json["slowest_second_rows"].as_array().unwrap().is_empty());
}

#[test]
fn a_report_tells_the_two_native_builds_apart() {
    let id = crate::game_identity::GameIdentity::from_manifest_title_and_sha("", &"ab".repeat(32))
        .unwrap();
    let temp = tempfile::tempdir().unwrap();
    for (lane, engine, name) in [
        (ExecutionLane::Dynamic, "dynamic", "dynamic"),
        (ExecutionLane::NativeResident, "native", "native-resident"),
        (ExecutionLane::NativeOverlays, "native", "native-overlays"),
        (ExecutionLane::LinkedRust, "native", "linked-rs"),
    ] {
        let video = crate::video_config::VideoConfig::default();
        let saved = Recorder::new(lane, None)
            .save(&temp.path().join(name), &id, "wgpu", true, &video)
            .unwrap();
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(saved).unwrap()).unwrap();
        assert_eq!(json["engine"], engine, "{name}");
        assert_eq!(json["execution_lane"], name);
    }
}

#[test]
fn target_follows_live_vi_registers_and_tv_clock() {
    use fn64_runtime::TvType;

    let mut rec = Recorder::new(ExecutionLane::Dynamic, None);
    for (tv, h, v) in [
        (TvType::Ntsc, 3093, 525),
        (TvType::Ntsc, 3093, 521),
        (TvType::Pal, 3177, 625),
    ] {
        fn64_abi::configure_tv_type(tv);
        fn64_abi::program_vi_mode_timing(h, v);
        let budget = crate::timing::vi_field_wall_duration(fn64_abi::vi_field_interval().unwrap());
        rec.complete(
            Some(Snapshot::at(Instant::now())),
            Duration::ZERO,
            budget,
            None,
        );
        let actual = rec.recent.back().unwrap().target_field_hz.unwrap();
        let expected = 2.0 * f64::from(tv.vi_clock_hz()) / f64::from((h + 1) * (v + 1));
        assert!((actual - expected).abs() < 0.0001);
    }
    assert!((rec.recent[0].target_field_hz.unwrap() - 59.826).abs() < 0.001);
    assert_ne!(rec.recent[0].target_field_hz, rec.recent[1].target_field_hz);
}

#[test]
fn present_interval_is_consumed_once() {
    let mut rec = Recorder::new(ExecutionLane::Dynamic, None);
    let t = Instant::now();
    rec.submitted(t, None);
    rec.submitted(t + Duration::from_millis(32), Some(t));
    for expected in [Some(32_000_000), None] {
        rec.complete(
            Some(Snapshot::at(Instant::now())),
            Duration::ZERO,
            Duration::from_millis(16),
            None,
        );
        let row = rec.recent.back().unwrap();
        assert_eq!(row.present_interval_ns, expected);
        assert_eq!(row.picture_age_ns, expected);
        assert_eq!(row.gap_slots, None);
        assert_eq!(row.dropped_slots, None);
    }
}

#[test]
fn cli_enables_export_only_on_request() {
    use crate::cli::{Cli, Knobs};
    use clap::Parser;
    let resolve = |args: &[&str]| Knobs::resolve(Cli::parse_from(args), None, |_| None).diagnostics;
    assert!(resolve(&["fn64"]).perf_report.is_none());
    let args = ["fn64", "--perf-report", "example.json"];
    assert_eq!(
        resolve(&args).perf_report.as_deref(),
        Some(Path::new("example.json"))
    );
    assert!(Cli::try_parse_from(args.into_iter().chain(["--perf-probe", "off"])).is_err());
}

#[test]
fn debt_is_attached_to_the_preceding_pump_and_all_its_copies() {
    let mut rec = Recorder::new(ExecutionLane::Dynamic, None);
    rec.record(Row {
        gap_slots: Some(8),
        ..pump(1)
    });
    let t = Instant::now();
    rec.next_start(t + Duration::from_millis(30), t);
    for copy in [rec.incidents[0], rec.recent[0], rec.slowest.unwrap()] {
        assert_eq!(copy.next_start_debt_ns, Some(STALL));
    }
}

#[test]
fn only_actual_audio_contributes_to_sound() {
    let mut totals = fn64_abi::PumpTotals::default();
    totals.rsp.paced_audio.suspended.wall_ns = STALL;
    totals.rsp.paced_audio.suspended.interpreter_ns = STALL / 2;
    totals.rsp.paced_audio.terminal.wall_ns = 5;
    totals.rsp.non_audio.terminal.wall_ns = STALL;
    totals.join_ns = 9;
    totals.deadline_ns = 13;
    let (sample, segments) = PumpSample::for_recorder(Default::default(), totals, 3 * STALL);
    assert_eq!(sample.audio_lle_ns, STALL + 5);
    assert_eq!(sample.audio_lle_rsp_ns, STALL / 2);
    assert_eq!(segments.non_audio_terminal.wall_ns, STALL);
    assert_eq!(sample.render_join_wait_ns, 9);
    assert_eq!(sample.render_join_wait_rdp_deadline_ns, 13);
}

#[cfg(unix)]
#[test]
fn sleeping_thread_is_off_cpu() {
    let mut rec = Recorder::new(ExecutionLane::Dynamic, None);
    let t = Instant::now();
    let start = rec.begin(t, t);
    std::thread::sleep(Duration::from_millis(30));
    rec.complete(start, t.elapsed(), Duration::from_millis(16), None);
    assert_eq!(rec.recent[0].late_cause, Some(Cause::OffCpu));
}

#[cfg(all(unix, fn64_runtime_rom))]
#[test]
#[ignore = "quiet host, optimized build only"]
fn perf_cost_three_arms() {
    use crate::cli::PerfProbe::{ClockOnly, Off};
    fn cpu() -> Duration {
        fn64_abi::thread_cpu_time().unwrap()
    }
    fn run(steps: usize) {
        for _ in 0..steps {
            assert!(fn64_abi::run_one_step());
        }
    }
    // A synthetic, continuously runnable guest. Calibrate once, then hold
    // guest work fixed across the three arms of every paired round.
    std::thread::spawn(|| {
        let entry = 0x8000_0400u32;
        let mut rom = vec![0; 0x2000];
        rom[..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        rom[8..12].copy_from_slice(&entry.to_be_bytes());
        rom[0x3b..0x3f].copy_from_slice(b"NTSE");
        // Increment a word in RDRAM in a tight loop.
        let code = [0x3c08_8010u32, 0x2529_0001, 0xad09_0000, 0x0800_0101, 0];
        for (slot, word) in rom[0x1000..].chunks_exact_mut(4).zip(code) {
            slot.copy_from_slice(&word.to_be_bytes());
        }
        let installed = fn64_session::PreparedRom::from_boot_bank_for_test(
            rom, 0x1000, 0x2000, entry, Default::default(),
        ).install();
        fn64_session::configure_interactive_observation();
        installed.start(Default::default()).unwrap();
        run(8);
        let t = cpu();
        run(16);
        let steps = (16 * 12_000_000 / ns(cpu()-t).max(1)).max(1) as usize;
        let mut samples = [Vec::new(), Vec::new(), Vec::new()];
        let arms = [Some(Off), Some(ClockOnly), None];
        for round in 0..15 {
            for j in 0..3 {
                let arm = (round + j) % 3;
                let mut rec = Recorder::new(ExecutionLane::Dynamic, arms[arm]);
                let t = cpu();
                for _ in 0..8 {
                    let wall = Instant::now();
                    let start = rec.begin(wall, wall);
                    run(steps);
                    rec.complete(start, wall.elapsed(), Duration::from_millis(16), None);
                }
                let elapsed = ns(cpu()-t) / 8;
                std::hint::black_box(&rec);
                samples[arm].push(elapsed);
            }
        }
        let [off, clock, full] = samples.map(|mut values| {
            values.sort_unstable();
            values[values.len()/2]
        });
        // Amplify the pair cost separately so a sub-per-mille effect is
        // visible even when the guest-work medians differ by more than it.
        let batch = |measure: bool| {
            let t = cpu();
            for _ in 0..100_000 {
                for _ in 0..2 {
                    let _ = std::hint::black_box(std::hint::black_box(measure).then(cpu));
                }
            }
            ns(cpu()-t)
        };
        let pair_ns = batch(true).saturating_sub(batch(false)) as f64 / 100_000.;
        eprintln!("steps={steps} off_ns={off} clock_only_ns={clock} full_ns={full} thread_clock_pair_ns={pair_ns:.1} pair_pct={:.4} full_pct={:.4}",
            100. * pair_ns / off as f64, 100. * (full as f64 / off as f64 - 1.));
        let _ = fn64_abi::teardown_and_reset_session();
    }).join().unwrap();
}

#[test]
fn finish_splits_nested_work_and_requires_evidence() {
    const MS: u64 = 1_000_000;
    let mut rec = Recorder::new(ExecutionLane::NativeOverlays, None);
    let mut plant = |wall: u64,
                     cpu: Option<u64>,
                     executor: u64,
                     nested: u64,
                     audio: u64,
                     join: u64,
                     pipeline: u64| {
        let start = Snapshot {
            cpu: Some(Duration::ZERO),
            totals: Default::default(),
            pipeline_ns: 0,
            ..Snapshot::at(rec.completed_at.unwrap_or(rec.epoch))
        };
        let mut end = start;
        end.at += Duration::from_millis(wall);
        end.cpu = cpu.map(Duration::from_millis);
        end.totals.executor_ns = executor * MS;
        end.totals.nested_ns = nested * MS;
        end.totals.join_ns = join * MS;
        end.totals.rsp.paced_audio.suspended.wall_ns = audio * MS;
        end.pipeline_ns = pipeline * MS;
        rec.finish(start, end, Duration::from_millis(16), None);
        let row = *rec.recent.back().unwrap();
        assert_eq!(row.guest_ns, (executor - nested) * MS);
        assert_eq!(row.sound_ns, audio * MS);
        assert_eq!(row.drawing_wait_ns, join * MS);
        row
    };
    // 20 ms in the guest, 3 in graphics, 14 joining the previous batch.
    let row = plant(37, Some(23), 37, 17, 0, 14, 0);
    assert_eq!(row.late_cause, Some(Cause::Guest));
    assert_eq!(row.other_ns, 3 * MS);
    let row = plant(34, Some(20), 34, 20, 6, 14, 0);
    assert_eq!(row.late_cause, Some(Cause::Unknown));
    assert_eq!(row.other_ns, 0);
    // Of the 18 ms of sound work only 3 ran inside the executor.
    assert_eq!(
        plant(30, Some(30), 15, 3, 18, 0, 0).late_cause,
        Some(Cause::Sound)
    );
    assert_eq!(
        plant(30, Some(30), 29, 0, 5, 0, 0).late_cause,
        Some(Cause::Unknown)
    );
    assert_eq!(
        plant(30, Some(10), 30, 12, 0, 12, 0).late_cause,
        Some(Cause::Guest)
    );
    assert_eq!(
        plant(30, Some(0), 0, 0, 0, 0, 30).late_cause,
        Some(Cause::FirstVisit)
    );
    assert_eq!(
        plant(30, None, 30, 0, 0, 0, 0).late_cause,
        Some(Cause::Unknown)
    );
    assert_eq!(
        plant(30, None, 0, 0, 0, 30, 0).late_cause,
        Some(Cause::DrawingWait)
    );
}

#[test]
fn slow_pump_debt_is_separate_from_small_gaps() {
    let mut rec = Recorder::new(ExecutionLane::Dynamic, None);
    let mut row = pump(1);
    row.wall_ns = 60_000_000;
    row.end_ns = row.wall_ns;
    rec.record(row);
    let at = |ms| rec.epoch + Duration::from_millis(ms);
    let (deadline, end) = (at(16), at(60));
    rec.next_start(end, deadline);
    assert_eq!(rec.recent[0].carried_lag_ns, Some(44_000_000));
    assert_eq!(rec.recent[0].next_start_gap_ns, Some(0));
    assert_eq!(rec.between_pumps_ns, 0);
    for i in 1..=4 {
        let mut row = pump(i + 1);
        row.end_ns = 60_000_000 + i * 3_000_000;
        rec.record(row);
        rec.next_start(
            rec.epoch + Duration::from_nanos(row.end_ns + 2_000_000),
            deadline,
        );
    }
    assert_eq!(rec.between_pumps_ns, 8_000_000);
    assert_eq!(rec.between_pumps, 0);
}

#[test]
fn a_late_start_alone_keeps_both_sides_after_wrap() {
    let mut rec = Recorder::new(ExecutionLane::Dynamic, None);
    for i in 1..=600 {
        rec.record(pump(i));
    }
    let scheduled = rec.epoch + Duration::from_millis(601 * 16);
    let mut start = scheduled + Duration::from_millis(500);
    let mut deadline = scheduled;
    for i in 601..1600 {
        start = start.max(deadline);
        rec.next_start(start, deadline);
        // Carry at most MAX_CATCH_UP into the next iteration.
        deadline = deadline.max(start - crate::timing::MAX_CATCH_UP) + Duration::from_millis(16);
        let mut row = pump(i);
        start += Duration::from_millis(1);
        row.end_ns = ns(start.duration_since(rec.epoch));
        rec.record(row);
    }
    assert_eq!(rec.between_pumps_ns, SECOND / 2);
    assert_eq!(rec.between_pumps, 1);
    assert_eq!(rec.late.iter().sum::<u64>(), 0);
    assert_eq!(rec.incidents.front().unwrap().pump, 475);
    let last = rec.incidents.back().unwrap();
    assert!(last.end_ns <= 601 * 16_000_000 + SECOND / 2 + CONTEXT);
    assert!(last.end_ns + 16_000_000 > 601 * 16_000_000 + SECOND / 2 + CONTEXT);
    assert_eq!(rec.incidents[125].next_start_gap_ns, Some(SECOND / 2));
    assert_eq!(rec.incidents[126].next_start_gap_ns, Some(0));
    assert_eq!(rec.incidents[126].carried_lag_ns, Some(35_000_000));
    assert_eq!(
        rec.incidents[125].next_start_cause,
        Some(StartCause::BetweenPumps)
    );
    assert_eq!(rec.incidents[125].next_start_debt_ns, Some(SECOND / 2));
}

#[test]
fn deadlines_absorb_jitter_but_preserve_a_real_deficit() {
    let mut rec = Recorder::new(ExecutionLane::Dynamic, None);
    let hz = fn64_runtime::CPU_CLOCK_HZ as u64;
    let edge = |i| fn64_runtime::EmulatedInstant::new(i * hz * 16 / 1000);
    let mut clock = crate::timing::EmulatedWallClock::new(edge(0u64), rec.epoch);
    let mut field = |rec: &mut Recorder, i: u64, work: u64, late: u64| {
        let at = rec.epoch + Duration::from_millis(i * 16 + late);
        let scheduled = clock.deadline(edge(i));
        let moved = clock.forgive_lag(scheduled, at);
        assert_eq!(moved, i >= 154);
        let start = rec.begin(at, scheduled).unwrap();
        let end = Snapshot {
            at: start.at + Duration::from_millis(work),
            ..start
        };
        rec.finish(
            start,
            end,
            Duration::from_millis(16),
            Some((clock.deadline(edge(i + 1)), edge(i + 1))),
        );
    };
    for i in 0..150 {
        field(&mut rec, i, if i == 75 { 14 } else { 1 }, 0);
    }
    let rates = serde_json::to_value(&rec.progress).unwrap();
    for rate in ["run", "slowest_second", "fastest_second"] {
        assert_eq!(rates[rate]["ratio"], 1.0);
    }
    // One second of guest time per two real seconds, despite repeated pacing reanchors.
    for i in 150..350 {
        field(&mut rec, i, 32, (i - 150) * 16);
    }
    let rates = serde_json::to_value(&rec.progress).unwrap();
    assert_eq!(rates["slowest_second"]["ratio"], 0.5);
    assert_eq!(rates["run"]["ratio"], 349. / 549.);
    let first = rec.slowest_second_rows.front().unwrap().pump;
    let last = rec.slowest_second_rows.back().unwrap().pump;
    for i in 350..4000 {
        field(&mut rec, i, 32, (i - 150) * 16);
    }
    assert_eq!(rec.between_pumps, 0);
    assert_eq!(rec.between_pumps_ns, 0);
    assert!(rec.incidents.front().unwrap().pump > last);
    assert_eq!(rec.slowest_second_rows.front().unwrap().pump, first);
    assert_eq!(rec.slowest_second_rows.back().unwrap().pump, last);
    assert!(rec.slowest_second_rows.len() >= 32);
}

#[test]
fn loads_undo_and_redo_keep_independent_speed_segments() {
    let mut rec = Recorder::new(ExecutionLane::Dynamic, None);
    let hz = fn64_runtime::CPU_CLOCK_HZ as u64;
    for (index, (base, percent)) in [(0, 75), (120, 75), (1, 50), (125, 100)]
        .into_iter()
        .enumerate()
    {
        if index > 0 {
            rec.loaded();
        }
        for i in 0..=100 {
            rec.record(Row {
                end_ns: index as u64 * 10 * SECOND + i * SECOND / 50,
                guest_cycle: Some(base * hz + i * hz * percent / 5000),
                ..pump(i)
            });
        }
        if index == 1 {
            let rates = serde_json::to_value(&rec.progress).unwrap();
            assert_eq!(rates["run"]["ratio"], 0.75);
            assert_eq!(rates["fastest_second"]["ratio"], 0.75);
        }
    }
    let rates = serde_json::to_value(&rec.progress).unwrap();
    assert_eq!(rates["loads"], 3);
    assert_eq!(rates["run"]["ratio"], 0.75);
    assert_eq!(rates["slowest_second"]["ratio"], 0.5);
    assert_eq!(rates["fastest_second"]["ratio"], 1.0);
    assert!(rec.slowest_second_rows.iter().all(|r| r.segment == 2));
}

#[test]
fn native_image_selection_inside_the_executor_is_first_visit_work() {
    let mut rec = Recorder::new(ExecutionLane::NativeOverlays, None);
    let mut start = Snapshot::at(rec.epoch);
    start.cpu = Some(Duration::ZERO);
    let mut end = start;
    let elapsed = Duration::from_nanos(STALL);
    end.at += elapsed;
    end.cpu = Some(elapsed);
    end.totals.executor_ns += STALL;
    end.totals.native_image_ns += STALL;
    rec.finish(start, end, Duration::from_millis(16), None);
    assert_eq!(rec.recent[0].late_cause, Some(Cause::FirstVisit));
}

#[test]
fn image_checks_inside_rsp_have_already_left_guest_time() {
    let mut rec = Recorder::new(ExecutionLane::NativeOverlays, None);
    let mut start = Snapshot::at(rec.epoch);
    start.cpu = Some(Duration::ZERO);
    let mut end = start;
    end.at += Duration::from_millis(30);
    end.cpu = Some(Duration::from_millis(30));
    end.totals.executor_ns += STALL;
    end.totals.nested_ns += 11_000_000;
    end.totals.rsp.non_audio.terminal.wall_ns += 11_000_000;
    end.totals.native_image_ns += 10_000_000;
    end.totals.rsp_image_ns += 10_000_000;
    rec.finish(start, end, Duration::from_millis(16), None);
    assert_eq!(rec.recent[0].guest_ns, 19_000_000);
    assert_eq!(rec.recent[0].late_cause, Some(Cause::Guest));
}
