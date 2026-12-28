//! Standalone Slice 1F Metal qualification tool (`fn64-motion-metal`).

mod cadence;
mod mutations;
mod pixels;
mod xctrace;

use std::path::PathBuf;

use cadence::{grade_cadence_run, CadenceRunInput, CadenceThresholdPolicy};
use mutations::run_all_negative_control_proofs;
use pixels::{analyze_flight_pixels, FlightPixelInput};
use xctrace::import_xctrace_dir;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!(
            "usage: fn64-motion-metal <self-test | grade-cadence | analyze-pixels | import-xctrace | policy-json>"
        );
        std::process::exit(2);
    }

    let exit_code = match args[0].as_str() {
        "self-test" => cmd_self_test(&args[1..]),
        "policy-json" => cmd_policy_json(),
        "grade-cadence" => cmd_grade_cadence(&args[1..]),
        "analyze-pixels" => cmd_analyze_pixels(&args[1..]),
        "import-xctrace" => cmd_import_xctrace(&args[1..]),
        other => {
            eprintln!("unknown subcommand: {other}");
            2
        }
    };
    std::process::exit(exit_code);
}

fn flag_value(args: &[String], flag: &str) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag && i + 1 < args.len() {
            return Some(args[i + 1].clone());
        }
        i += 1;
    }
    None
}

fn cmd_policy_json() -> i32 {
    use sha2::Digest as _;
    let policy = CadenceThresholdPolicy::slice_1();
    let canonical = serde_json::to_string(&policy).expect("serialize canonical policy");
    let digest = format!("{:x}", sha2::Sha256::digest(canonical.as_bytes()));
    let envelope = serde_json::json!({
        "policy": policy,
        "policy_sha256": digest,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&envelope).expect("serialize policy envelope")
    );
    0
}

fn cmd_self_test(args: &[String]) -> i32 {
    let report = run_all_negative_control_proofs();
    let json = serde_json::to_string_pretty(&report).expect("serialize self-test report");
    if let Some(out) = flag_value(args, "--out") {
        if let Err(e) = std::fs::write(&out, &json) {
            eprintln!("failed writing {out}: {e}");
            return 2;
        }
    } else {
        println!("{json}");
    }
    if report.passed {
        0
    } else {
        1
    }
}

fn cmd_grade_cadence(args: &[String]) -> i32 {
    let Some(input_path) = flag_value(args, "--input") else {
        eprintln!("grade-cadence requires --input <path>");
        return 2;
    };
    let text = match std::fs::read_to_string(&input_path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("failed reading {input_path}: {e}");
            return 2;
        }
    };
    let input: CadenceRunInput = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("invalid cadence run JSON: {e}");
            return 2;
        }
    };
    let policy = if let Some(policy_path) = flag_value(args, "--policy") {
        match std::fs::read_to_string(&policy_path)
            .ok()
            .and_then(|s| serde_json::from_str::<CadenceThresholdPolicy>(&s).ok())
        {
            Some(p) => p,
            None => {
                eprintln!("invalid policy JSON at {policy_path}");
                return 2;
            }
        }
    } else {
        CadenceThresholdPolicy::slice_1()
    };
    let report = grade_cadence_run(&input, &policy);
    let json = serde_json::to_string_pretty(&report).expect("serialize cadence metrics");
    if let Some(out) = flag_value(args, "--out") {
        if let Err(e) = std::fs::write(&out, &json) {
            eprintln!("failed writing {out}: {e}");
            return 2;
        }
    } else {
        println!("{json}");
    }
    if report.passed {
        0
    } else {
        1
    }
}

fn cmd_analyze_pixels(args: &[String]) -> i32 {
    let Some(flight_path) = flag_value(args, "--flight") else {
        eprintln!("analyze-pixels requires --flight <path>");
        return 2;
    };
    let text = match std::fs::read_to_string(&flight_path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("failed reading {flight_path}: {e}");
            return 2;
        }
    };
    let input: FlightPixelInput = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("invalid visual flight JSON: {e}");
            return 2;
        }
    };
    let report = analyze_flight_pixels(&input);
    let json = serde_json::to_string_pretty(&report).expect("serialize visual report");
    if let Some(out) = flag_value(args, "--out") {
        if let Err(e) = std::fs::write(&out, &json) {
            eprintln!("failed writing {out}: {e}");
            return 2;
        }
    } else {
        println!("{json}");
    }
    if report.passed {
        0
    } else {
        1
    }
}

fn cmd_import_xctrace(args: &[String]) -> i32 {
    let Some(export_dir) = flag_value(args, "--export-dir") else {
        eprintln!("import-xctrace requires --export-dir <dir>");
        return 2;
    };
    let run_id = flag_value(args, "--run-id").unwrap_or_else(|| "xctrace-run".to_owned());
    let source_rate_hz: u32 = flag_value(args, "--source-hz")
        .and_then(|s| s.parse().ok())
        .unwrap_or(60);
    let host_hz: u32 = flag_value(args, "--host-hz")
        .and_then(|s| s.parse().ok())
        .unwrap_or(120);
    let contention = flag_value(args, "--contention-xml").map(PathBuf::from);
    let run = match import_xctrace_dir(
        &PathBuf::from(export_dir),
        &run_id,
        source_rate_hz,
        host_hz,
        contention.as_deref(),
    ) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("import-xctrace failed: {e}");
            return 1;
        }
    };
    let json = serde_json::to_string_pretty(&run).expect("serialize imported run");
    if let Some(out) = flag_value(args, "--out") {
        if let Err(e) = std::fs::write(&out, &json) {
            eprintln!("failed writing {out}: {e}");
            return 2;
        }
    } else {
        println!("{json}");
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negative_control_mutation_proofs_all_fail_their_exact_detectors() {
        let report = run_all_negative_control_proofs();
        assert!(report.baseline_passed, "clean baseline must pass");
        assert_eq!(report.rows.len(), 11);
        for row in &report.rows {
            assert!(
                row.detected,
                "mutation `{}` was NOT caught by `{}` (observed: {:?})",
                row.id, row.expected_detector_prefix, row.observed_codes
            );
        }
        assert!(report.passed);
    }

    #[test]
    fn xctrace_importer_rejects_missing_symbols_and_swap_gaps() {
        let dir = std::env::temp_dir().join(format!(
            "fn64-motion-metal-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("display-surface-swap.xml"),
            "<node><row><swap-id>10</swap-id></row><row><swap-id>12</swap-id></row></node>",
        )
        .unwrap();
        std::fs::write(
            dir.join("ca-client-presented-handler.xml"),
            "<node><row><drawable-id>1</drawable-id><presented-ns>8333333</presented-ns></row></node>",
        )
        .unwrap();
        // Missing runtime-telemetry.json MUST fail closed!
        assert!(
            import_xctrace_dir(&dir, "gap-test", 60, 120, None).is_err(),
            "missing runtime-telemetry.json must fail closed"
        );
        std::fs::write(
            dir.join("runtime-telemetry.json"),
            r#"{"schema":"fn64.motion-runtime-telemetry.v1","scheduled_slots":120,"callback_timeouts":0,"unretired_reuses":0,"budget_overruns":0,"guest_drift_exceeded":false}"#,
        )
        .unwrap();
        let run = import_xctrace_dir(&dir, "gap-test", 60, 120, None).unwrap();
        let graded = grade_cadence_run(&run, &CadenceThresholdPolicy::slice_1());
        assert!(!graded.passed);
        assert!(graded.failure_codes.iter().any(|c| c.starts_with("swap_id_gaps")));
        assert!(graded
            .failure_codes
            .iter()
            .any(|c| c == "missing_contention_symbols"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
