//! Bounded R3 clean-save-moment census runner for representative corpus ROMs.
//!
//! Boots one ROM headlessly with `FN64_SAVE_MOMENT_CENSUS` armed, runs up to
//! `--fields` VI fields (bounded by `--timeout-secs`), issues periodic
//! non-invasive `Save` and `LiveLoadUndo` probes across all three R3 rules,
//! and prints a single clean-room JSON summary keyed solely by SHA-12.

use fn64_abi::save_moment_census::{
    self, CommandKind, CommandProbeRecord, CommandWaitOutcome, CosEscalationTriggers,
    FloatDistribution, IntDistribution, RuleWaitSample, COS_TRIGGER_CONSECUTIVE_VI_LIMIT,
};
use fn64_session::headless::{boot_prepared_with_wgpu_knobs, BootOptions, SaveTypeChoice};
use std::path::PathBuf;
use std::time::{Duration, Instant};

struct Args {
    rom: PathBuf,
    fields: u64,
    probe_start_field: u64,
    probe_interval: u64,
    timeout_secs: u64,
    deferred_gpu: bool,
    input_pulse: bool,
}

fn parse_args() -> Args {
    let mut rom = None;
    let mut fields = 720u64;
    let mut probe_start_field = 30u64;
    let mut probe_interval = 15u64;
    let mut timeout_secs = 60u64;
    let mut deferred_gpu = false;
    let mut input_pulse = true;

    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut next_val = |flag: &str| {
            it.next()
                .unwrap_or_else(|| panic!("{flag} requires a value"))
        };
        match arg.as_str() {
            "--rom" => rom = Some(PathBuf::from(next_val("--rom"))),
            "--fields" => fields = next_val("--fields").parse().expect("--fields integer"),
            "--probe-start" => {
                probe_start_field = next_val("--probe-start")
                    .parse()
                    .expect("--probe-start integer")
            }
            "--probe-interval" => {
                probe_interval = next_val("--probe-interval")
                    .parse()
                    .expect("--probe-interval integer")
            }
            "--timeout-secs" => {
                timeout_secs = next_val("--timeout-secs")
                    .parse()
                    .expect("--timeout-secs integer")
            }
            "--readback-mode" => match next_val("--readback-mode").as_str() {
                "materialize" => deferred_gpu = false,
                "deferred" => deferred_gpu = true,
                other => panic!("unknown --readback-mode {other:?} (use materialize|deferred)"),
            },
            "--no-input-pulse" => input_pulse = false,
            other => panic!("unknown argument {other}"),
        }
    }
    Args {
        rom: rom.expect("usage: save_moment_census_probe --rom <path> [--fields N] [--timeout-secs S] [--readback-mode materialize|deferred]"),
        fields,
        probe_start_field,
        probe_interval: probe_interval.max(1),
        timeout_secs,
        deferred_gpu,
        input_pulse,
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn fmt_int_dist(d: IntDistribution) -> String {
    format!(
        "{{\"count\":{},\"p50\":{},\"p95\":{},\"p99\":{},\"max\":{}}}",
        d.count, d.p50, d.p95, d.p99, d.max
    )
}

fn fmt_float_dist(d: FloatDistribution) -> String {
    format!(
        "{{\"count\":{},\"p50\":{:.3},\"p95\":{:.3},\"p99\":{:.3},\"max\":{:.3}}}",
        d.count, d.p50, d.p95, d.p99, d.max
    )
}

fn fmt_triggers(t: CosEscalationTriggers) -> String {
    format!(
        "{{\"no_cut_in_600_vi\":{},\"p99_wait_over_60_vi\":{},\"permanent_block\":{},\"any_fired\":{}}}",
        t.no_cut_in_600_vi,
        t.p99_wait_over_60_vi,
        t.permanent_block,
        t.any_fired()
    )
}

fn summarize_rule_waits(
    probes: &[CommandProbeRecord],
    kind: CommandKind,
    select: impl Fn(&CommandProbeRecord) -> &RuleWaitSample,
) -> String {
    let mut reached = 0u64;
    let mut limit = 0u64;
    let mut vi_off = 0u64;
    let mut unsupported = 0u64;
    let mut censored = 0u64;
    let mut vi_waits = Vec::new();
    let mut wall_waits = Vec::new();
    let mut step_waits = Vec::new();

    for probe in probes.iter().filter(|p| p.kind == kind) {
        let s = select(probe);
        match s.outcome {
            CommandWaitOutcome::CutReached => {
                reached += 1;
                vi_waits.push(s.vi_opportunities_waited);
                wall_waits.push(s.wall_ms_waited);
                step_waits.push(s.steps_waited);
            }
            CommandWaitOutcome::OpportunityLimit => {
                limit += 1;
                vi_waits.push(s.vi_opportunities_waited);
                wall_waits.push(s.wall_ms_waited);
            }
            CommandWaitOutcome::ViOff => vi_off += 1,
            CommandWaitOutcome::Unsupported => unsupported += 1,
            CommandWaitOutcome::CensoredTraceEnd => {
                censored += 1;
                vi_waits.push(s.vi_opportunities_waited);
                wall_waits.push(s.wall_ms_waited);
            }
        }
    }

    format!(
        "{{\"reached\":{reached},\"limit\":{limit},\"vi_off\":{vi_off},\"unsupported\":{unsupported},\"censored\":{censored},\"vi_wait\":{},\"wall_ms\":{},\"steps\":{}}}",
        fmt_int_dist(IntDistribution::from_samples(vi_waits)),
        fmt_float_dist(FloatDistribution::from_samples(wall_waits)),
        fmt_int_dist(IntDistribution::from_samples(step_waits)),
    )
}

fn format_top_causes(map: &std::collections::BTreeMap<String, u64>, max_entries: usize) -> String {
    let mut items: Vec<(&String, &u64)> = map.iter().collect();
    items.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    items.truncate(max_entries);
    let inner: Vec<String> = items
        .into_iter()
        .map(|(k, v)| format!("{}:{}", json_escape(k), v))
        .collect();
    format!("{{{}}}", inner.join(","))
}

fn format_top_causes_static(
    map: &std::collections::BTreeMap<&'static str, u64>,
    max_entries: usize,
) -> String {
    let owned: std::collections::BTreeMap<String, u64> =
        map.iter().map(|(&k, &v)| (k.to_string(), v)).collect();
    format_top_causes(&owned, max_entries)
}

fn main() {
    let args = parse_args();
    let started = Instant::now();
    let deadline = started + Duration::from_secs(args.timeout_secs);

    let raw = std::fs::read(&args.rom).expect("read ROM bytes");
    let options = BootOptions {
        save_type: SaveTypeChoice::Inferred,
        audio: None,
        log_tag: "save-moment-census",
        wait_pc_telemetry: false,
        host_kernel: false,
        save_storage: None,
        diag_entry_count: None,
        diag_ipl3_stage2: false,
        caches: fn64_runtime::CacheModel::Coherent,
    };
    let prepared = options.prepare(&raw);
    drop(raw);

    let readback_mode = if args.deferred_gpu {
        fn64_render_wgpu::DpcReadbackMode::DeferredGpuResident
    } else {
        fn64_render_wgpu::DpcReadbackMode::MaterializeHostDigest
    };
    let knobs = fn64_render_wgpu::WgpuKnobs {
        dpc_readback_mode: readback_mode,
        ..fn64_render_wgpu::WgpuKnobs::default()
    };

    save_moment_census::set_enabled(true);
    let info = boot_prepared_with_wgpu_knobs(prepared, options, None, knobs);
    let sha12 = &info.rom_sha256_hex[..12.min(info.rom_sha256_hex.len())];
    let save_type_name = info.save_type;
    let host_kernel = info.host_kernel;

    let mut fields_completed = 0u64;
    let mut timed_out = false;
    let mut crashed: Option<String> = None;
    let mut probe_toggle = false;

    while fields_completed < args.fields {
        if Instant::now() >= deadline {
            timed_out = true;
            break;
        }
        // Generic title-agnostic input pulse to progress past splash/title screens.
        if args.input_pulse {
            let phase = fields_completed % 90;
            let buttons: u16 = if (55..60).contains(&phase) {
                0x1000 // Start
            } else if (75..80).contains(&phase) {
                0x8000 // A
            } else {
                0
            };
            fn64_abi::set_controller_state(0, buttons, 0, 0);
        }

        if fields_completed >= args.probe_start_field
            && (fields_completed - args.probe_start_field).is_multiple_of(args.probe_interval)
        {
            let kind = if probe_toggle {
                CommandKind::LiveLoadUndo
            } else {
                CommandKind::Save
            };
            probe_toggle = !probe_toggle;
            let _ = save_moment_census::begin_command_probe(kind, COS_TRIGGER_CONSECUTIVE_VI_LIMIT);
        }

        let start_vi = fn64_abi::device_trace_summary().vi_interrupts;
        let mut advances_without_vi = 0u32;
        while fn64_abi::device_trace_summary().vi_interrupts == start_vi {
            if Instant::now() >= deadline {
                timed_out = true;
                break;
            }
            match fn64_abi::try_run_one_step() {
                Ok(true) => {}
                Ok(false) => {
                    let Some(next) = fn64_abi::next_device_deadline() else {
                        crashed = Some("no_progress_no_deadline".to_string());
                        break;
                    };
                    if let Err(report) =
                        fn64_abi::try_advance_virtual_time(next.max(fn64_abi::sim_time()))
                    {
                        crashed = Some(report.message);
                        break;
                    }
                    advances_without_vi += 1;
                    if advances_without_vi > 50_000 {
                        timed_out = true;
                        break;
                    }
                }
                Err(report) => {
                    crashed = Some(report.message);
                    break;
                }
            }
        }
        if timed_out || crashed.is_some() {
            break;
        }
        // Drain presentation slots like the shell does.
        let _ = fn64_abi::take_presented_source_field();
        let _ = fn64_abi::take_presented_post_vi_field();
        fields_completed += 1;
    }

    let (gfx_tasks, audio_tasks) = fn64_abi::task_counts();
    let s = save_moment_census::summary();
    let wall_secs = started.elapsed().as_secs_f64();
    let mode_str = if args.deferred_gpu {
        "deferred"
    } else {
        "materialize"
    };

    let save_today = summarize_rule_waits(&s.command_probes, CommandKind::Save, |p| &p.today);
    let save_quiet_any_strict = summarize_rule_waits(&s.command_probes, CommandKind::Save, |p| {
        &p.quiet_any_strict_raw
    });
    let save_quiet_any_no_gpu = summarize_rule_waits(&s.command_probes, CommandKind::Save, |p| {
        &p.quiet_any_no_gpu_raw
    });
    let save_quiet_cut_strict = summarize_rule_waits(&s.command_probes, CommandKind::Save, |p| {
        &p.quiet_cut_strict_raw
    });
    let save_quiet_cut_no_gpu = summarize_rule_waits(&s.command_probes, CommandKind::Save, |p| {
        &p.quiet_cut_no_gpu_raw
    });
    let save_quiet_cut_no_gpu_proj =
        summarize_rule_waits(&s.command_probes, CommandKind::Save, |p| {
            &p.quiet_cut_no_gpu_projected
        });

    let load_today =
        summarize_rule_waits(&s.command_probes, CommandKind::LiveLoadUndo, |p| &p.today);
    let load_quiet_any_strict =
        summarize_rule_waits(&s.command_probes, CommandKind::LiveLoadUndo, |p| {
            &p.quiet_any_strict_raw
        });
    let load_quiet_any_no_gpu =
        summarize_rule_waits(&s.command_probes, CommandKind::LiveLoadUndo, |p| {
            &p.quiet_any_no_gpu_raw
        });
    let load_quiet_cut_strict =
        summarize_rule_waits(&s.command_probes, CommandKind::LiveLoadUndo, |p| {
            &p.quiet_cut_strict_raw
        });
    let load_quiet_cut_no_gpu =
        summarize_rule_waits(&s.command_probes, CommandKind::LiveLoadUndo, |p| {
            &p.quiet_cut_no_gpu_raw
        });
    let load_quiet_cut_no_gpu_proj =
        summarize_rule_waits(&s.command_probes, CommandKind::LiveLoadUndo, |p| {
            &p.quiet_cut_no_gpu_projected
        });

    let crashed_json = match &crashed {
        Some(msg) => json_escape(msg),
        None => "null".to_string(),
    };

    println!(
        "{{\
        \"rom_sha12\":{},\
        \"save_type\":{},\
        \"host_kernel\":{},\
        \"readback_mode\":{},\
        \"target_fields\":{},\
        \"fields_completed\":{},\
        \"wall_secs\":{:.3},\
        \"timed_out\":{},\
        \"crashed\":{},\
        \"gfx_tasks\":{},\
        \"audio_tasks\":{},\
        \"parks_total\":{},\
        \"opportunities_total\":{},\
        \"opportunities_qualifying_present\":{},\
        \"opportunities_crossed_missed\":{},\
        \"opportunities_without_park\":{},\
        \"opportunities_skipped_join\":{},\
        \"opportunities_unsupported_present\":{},\
        \"opportunities_blank\":{},\
        \"opportunities_fallback\":{},\
        \"cuts_strict_raw\":{},\
        \"cuts_no_gpu_raw\":{},\
        \"cuts_strict_projected\":{},\
        \"cuts_no_gpu_projected\":{},\
        \"exact_hits_delta_zero_all_vi_parks\":{},\
        \"exact_hits_delta_zero_strict_cuts\":{},\
        \"exact_hits_delta_zero_no_gpu_cuts\":{},\
        \"overshoot_delta\":{},\
        \"max_gap_strict_raw\":{},\
        \"max_gap_no_gpu_raw\":{},\
        \"max_gap_no_gpu_projected\":{},\
        \"dpc_discarded_tail_parks\":{},\
        \"rsp_missing_image_parks\":{},\
        \"unresolved_gpu_target_vi_parks\":{},\
        \"flash_matured_unsettled_parks\":{},\
        \"today_blocker_late_fail_parks\":{},\
        \"sole_cause_vi_parks_raw\":{},\
        \"joint_cause_vi_parks_raw\":{},\
        \"triggers_strict_raw\":{},\
        \"triggers_no_gpu_raw\":{},\
        \"triggers_no_gpu_projected\":{},\
        \"save\":{{\"today\":{},\"quiet_any_strict_raw\":{},\"quiet_any_no_gpu_raw\":{},\"quiet_cut_strict_raw\":{},\"quiet_cut_no_gpu_raw\":{},\"quiet_cut_no_gpu_projected\":{}}},\
        \"load_undo\":{{\"today\":{},\"quiet_any_strict_raw\":{},\"quiet_any_no_gpu_raw\":{},\"quiet_cut_strict_raw\":{},\"quiet_cut_no_gpu_raw\":{},\"quiet_cut_no_gpu_projected\":{}}}\
        }}",
        json_escape(sha12),
        json_escape(&save_type_name),
        host_kernel,
        json_escape(mode_str),
        args.fields,
        fields_completed,
        wall_secs,
        timed_out,
        crashed_json,
        gfx_tasks,
        audio_tasks,
        s.parks_total,
        s.opportunities_total,
        s.opportunities_qualifying_present,
        s.opportunities_crossed_missed,
        s.opportunities_without_park,
        s.opportunities_skipped_join,
        s.opportunities_unsupported_present,
        s.opportunities_blank,
        s.opportunities_fallback,
        s.cuts_strict_raw,
        s.cuts_no_gpu_raw,
        s.cuts_strict_projected,
        s.cuts_no_gpu_projected,
        s.exact_hits_delta_zero_all_vi_parks,
        s.exact_hits_delta_zero_strict_cuts,
        s.exact_hits_delta_zero_no_gpu_cuts,
        fmt_int_dist(s.overshoot_delta),
        s.max_consecutive_vi_without_cut_strict_raw,
        s.max_consecutive_vi_without_cut_no_gpu_raw,
        s.max_consecutive_vi_without_cut_no_gpu_projected,
        s.dpc_discarded_tail_parks,
        s.rsp_missing_image_parks,
        s.unresolved_gpu_target_vi_parks,
        s.flash_matured_unsettled_parks,
        s.today_blocker_late_fail_parks,
        format_top_causes_static(&s.sole_cause_vi_parks_raw, 8),
        format_top_causes(&s.joint_cause_vi_parks_raw, 8),
        fmt_triggers(s.triggers_strict_raw),
        fmt_triggers(s.triggers_no_gpu_raw),
        fmt_triggers(s.triggers_no_gpu_projected),
        save_today,
        save_quiet_any_strict,
        save_quiet_any_no_gpu,
        save_quiet_cut_strict,
        save_quiet_cut_no_gpu,
        save_quiet_cut_no_gpu_proj,
        load_today,
        load_quiet_any_strict,
        load_quiet_any_no_gpu,
        load_quiet_cut_strict,
        load_quiet_cut_no_gpu,
        load_quiet_cut_no_gpu_proj,
    );

    save_moment_census::set_enabled(false);
    let _ = fn64_abi::teardown_and_reset_session();
}
