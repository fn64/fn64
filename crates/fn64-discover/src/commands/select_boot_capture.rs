//! Select one complete capture using the same preparation as the whole-ROM gate.

use super::gate_rom_recompile::capture_unsupported_count;
use fn64_discover::boot_capture::{
    run_deterministic_boot_capture, BootCaptureConfigV1, BootCaptureReceiptV1, RspLaunchPolicyV1,
    BOOT_CAPTURE_LADDER_V1,
};
use serde::Serialize;
use std::path::{Path, PathBuf};

#[derive(clap::Args, Debug)]
pub struct Args {
    #[arg(long)]
    rom: PathBuf,
    /// New file for the selected receipt. The attempt report goes to stdout.
    #[arg(long)]
    output: PathBuf,
}

#[derive(Debug, Serialize)]
struct Attempt {
    instruction_budget: u32,
    rsp_launch_policy: RspLaunchPolicyV1,
    #[serde(flatten)]
    outcome: Outcome,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Outcome {
    CaptureRefused {
        error: String,
    },
    PreparationRefused {
        rsp_modeled_tasks: u32,
        error: String,
    },
    Prepared {
        rsp_modeled_tasks: u32,
        unsupported_destinations: u64,
    },
}

struct Selection {
    attempts: Vec<Attempt>,
    selected: Option<(usize, BootCaptureReceiptV1)>,
}

fn select(
    mut capture: impl FnMut(BootCaptureConfigV1) -> Result<BootCaptureReceiptV1, String>,
    mut prepare: impl FnMut(&BootCaptureReceiptV1) -> Result<u64, String>,
) -> Selection {
    let mut attempts = Vec::new();
    let mut selected = None;
    let mut best = None;
    for config in BOOT_CAPTURE_LADDER_V1 {
        let outcome = match capture(config) {
            Err(error) => Outcome::CaptureRefused { error },
            Ok(receipt) => {
                let rsp_modeled_tasks = receipt.rsp_modeled_tasks;
                match prepare(&receipt) {
                    Err(error) => Outcome::PreparationRefused {
                        rsp_modeled_tasks,
                        error,
                    },
                    Ok(unsupported_destinations) => {
                        if best.is_none_or(|count| unsupported_destinations < count) {
                            best = Some(unsupported_destinations);
                            selected = Some((attempts.len(), receipt));
                        }
                        Outcome::Prepared {
                            rsp_modeled_tasks,
                            unsupported_destinations,
                        }
                    }
                }
            }
        };
        attempts.push(Attempt {
            instruction_budget: config.instruction_budget,
            rsp_launch_policy: config.rsp_launch_policy,
            outcome,
        });
        if best == Some(0) {
            break;
        }
    }
    Selection { attempts, selected }
}

pub fn run(args: Args) -> Result<(), crate::CommandError> {
    if args
        .output
        .try_exists()
        .map_err(|e| format!("checking output: {e}"))?
    {
        return Err("receipt output already exists".into());
    }
    let bytes = super::boot_capture::read_rom_bounded(&args.rom)?;
    let detailed = fn64_discover::run_discovery_auto_detailed(&bytes)
        .map_err(|e| format!("automatic discovery rejected the ROM: {e:?}"))?;
    drop(bytes);
    let selection = select(
        |cfg| run_deterministic_boot_capture(&detailed.rom, cfg).map_err(|e| e.to_string()),
        |receipt| capture_unsupported_count(&detailed, receipt),
    );
    let publication = publish(&args.output, &selection);
    let selected_index = publication
        .as_ref()
        .ok()
        .and_then(|_| selection.selected.as_ref().map(|(index, _)| index));
    println!(
        "{}",
        serde_json::json!({
            "normalized_rom_sha256": detailed.rom.sha256,
            "attempts": selection.attempts,
            "selected_index": selected_index,
        })
    );
    publication?;
    if selection.selected.is_none() {
        return Err("no capture passed gate preparation".into());
    }
    Ok(())
}

fn publish(path: &Path, selection: &Selection) -> Result<(), String> {
    let Some((_, receipt)) = &selection.selected else {
        return Ok(());
    };
    let mut bytes =
        serde_json::to_vec_pretty(receipt).map_err(|e| format!("serializing receipt: {e}"))?;
    bytes.push(b'\n');
    fn64_discover::workspace_artifacts::publish_new(&Path::new(".").join(path), &bytes)
        .map_err(|e| format!("publishing receipt: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt(config: BootCaptureConfigV1) -> Result<BootCaptureReceiptV1, String> {
        Ok(BootCaptureReceiptV1 {
            schema: String::new(),
            normalized_rom_sha256: String::new(),
            instruction_budget: config.instruction_budget,
            retired_instructions: 1,
            rsp_launch_policy: config.rsp_launch_policy,
            rsp_modeled_tasks: u32::from(!config.rsp_launch_policy.is_stop_at_first_launch()),
            superseded_banks: 0,
            deterministic_runs: 2,
            banks: Vec::new(),
        })
    }

    #[test]
    fn a_later_zero_wins_and_stops_capture() {
        let mut scores = [1, 2, 0].into_iter();
        let result = select(receipt, |_| Ok(scores.next().unwrap()));
        assert_eq!(result.attempts.len(), 3);
        assert_eq!(
            result.selected,
            Some((2, receipt(BOOT_CAPTURE_LADDER_V1[2]).unwrap()))
        );
    }

    #[test]
    fn first_zero_does_no_extra_work() {
        let result = select(receipt, |_| Ok(0));
        assert_eq!(result.attempts.len(), 1);
        assert_eq!(result.selected.unwrap().0, 0);
    }

    #[test]
    fn rejected_capture_and_preparation_cannot_replace_a_scored_receipt() {
        let result = select(
            |cfg| {
                if cfg == BOOT_CAPTURE_LADDER_V1[1] {
                    Err("capture refused".into())
                } else {
                    receipt(cfg)
                }
            },
            |r| {
                if r.rsp_modeled_tasks > 0 {
                    Err("composition refused".into())
                } else {
                    Ok(1)
                }
            },
        );
        assert_eq!(result.attempts.len(), BOOT_CAPTURE_LADDER_V1.len());
        assert_eq!(
            result.selected,
            Some((0, receipt(BOOT_CAPTURE_LADDER_V1[0]).unwrap()))
        );
    }

    #[test]
    fn earliest_minimum_survives_ties_and_worse_attempts() {
        let mut scores = [4, 2, 2, 3].into_iter();
        let result = select(receipt, |_| Ok(scores.next().unwrap()));
        assert_eq!(result.attempts.len(), 4);
        assert_eq!(
            result.selected,
            Some((1, receipt(BOOT_CAPTURE_LADDER_V1[1]).unwrap()))
        );
    }

    #[test]
    fn refusals_are_retained_and_never_scored() {
        let result = select(
            |cfg| {
                if cfg == BOOT_CAPTURE_LADDER_V1[0] {
                    Err("capture".into())
                } else {
                    receipt(cfg)
                }
            },
            |_| Err("admission".into()),
        );
        assert!(result.selected.is_none());
        assert_eq!(result.attempts.len(), 4);
        assert!(
            matches!(&result.attempts[0].outcome, Outcome::CaptureRefused { error } if error == "capture")
        );
        assert!(result.attempts[1..].iter().all(|a| matches!(&a.outcome, Outcome::PreparationRefused { error, .. } if error == "admission")));
    }

    #[test]
    fn publication_keeps_one_complete_receipt_and_never_clobbers() {
        use fn64_discover::boot_capture::BootCaptureBankV1;
        let dir = std::env::temp_dir().join(format!(
            "fn64-selector-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("capture.json");
        let refused = select(receipt, |_| Err("refused".into()));
        publish(&path, &refused).unwrap();
        assert!(!path.exists());
        let result = select(
            |cfg| {
                let mut r = receipt(cfg)?;
                r.banks.push(BootCaptureBankV1 {
                    bank: "test".into(),
                    va_start: 4,
                    va_end: 8,
                    physical_start: 4,
                    bytes_sha256: String::new(),
                    bytes: cfg.instruction_budget.to_be_bytes().to_vec(),
                    seed_roots: vec![4],
                    generation: 0,
                });
                Ok(r)
            },
            |r| {
                Ok(u64::from(
                    r.instruction_budget == BOOT_CAPTURE_LADDER_V1[0].instruction_budget,
                ))
            },
        );
        publish(&path, &result).unwrap();
        let other = select(receipt, |_| Ok(0));
        assert!(publish(&path, &other).is_err());
        let actual = std::fs::read(&path).unwrap();
        let (index, winner) = result.selected.unwrap();
        assert_eq!(index, 1);
        assert_eq!(
            actual,
            format!("{}\n", serde_json::to_string_pretty(&winner).unwrap()).as_bytes()
        );
        assert_eq!(
            serde_json::from_slice::<BootCaptureReceiptV1>(&actual).unwrap(),
            winner
        );
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
