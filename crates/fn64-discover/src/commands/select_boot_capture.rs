//! Select one complete capture using the same preparation as the whole-ROM gate.

use super::gate_rom_recompile::{capture_preparation_score, CapturePreparationScore};
use fn64_discover::boot_capture::{
    run_deterministic_boot_capture, BootCaptureConfigV1, BootCaptureReceiptV1,
    BootCaptureViCadenceV2, BootInputScheduleV1, RspLaunchPolicyV1, BOOT_CAPTURE_ANALOG_LADDER_V2,
    BOOT_CAPTURE_CADENCE_LADDER_V2, BOOT_CAPTURE_LADDER_V1, BOOT_CAPTURE_MENU_LADDER_V2,
    BOOT_CAPTURE_SCRIPTED_LADDER_V2,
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
    #[serde(skip_serializing_if = "BootInputScheduleV1::is_neutral")]
    input_schedule: BootInputScheduleV1,
    #[serde(skip_serializing_if = "BootCaptureViCadenceV2::is_legacy")]
    vi_cadence: BootCaptureViCadenceV2,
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
    mut prepare: impl FnMut(&BootCaptureReceiptV1) -> Result<CapturePreparationScore, String>,
) -> Selection {
    let mut attempts = Vec::new();
    let mut selected = None;
    let mut best: Option<CapturePreparationScore> = None;

    let mut run_rungs = |rungs: &[BootCaptureConfigV1],
                         best: &mut Option<CapturePreparationScore>|
     -> bool {
        for &config in rungs {
            let outcome = match capture(config) {
                Err(error) => Outcome::CaptureRefused { error },
                Ok(receipt) => {
                    let rsp_modeled_tasks = receipt.rsp_modeled_tasks;
                    match prepare(&receipt) {
                        Err(error) => Outcome::PreparationRefused {
                            rsp_modeled_tasks,
                            error,
                        },
                        Ok(score) => {
                            if best.is_none_or(|prev| {
                                score.unsupported_destinations < prev.unsupported_destinations
                            }) {
                                *best = Some(score);
                                selected = Some((attempts.len(), receipt));
                            }
                            Outcome::Prepared {
                                rsp_modeled_tasks,
                                unsupported_destinations: score.unsupported_destinations,
                            }
                        }
                    }
                }
            };
            attempts.push(Attempt {
                instruction_budget: config.instruction_budget,
                rsp_launch_policy: config.rsp_launch_policy,
                input_schedule: config.input_schedule,
                vi_cadence: config.vi_cadence,
                outcome,
            });
            if best.is_some_and(|score| score.unsupported_destinations == 0) {
                return true;
            }
        }
        false
    };

    // An earlier success without outside-mapping targets skips the longer searches.
    if run_rungs(&BOOT_CAPTURE_LADDER_V1, &mut best) {
        return Selection { attempts, selected };
    }
    for tail in [
        &BOOT_CAPTURE_SCRIPTED_LADDER_V2[..],
        &BOOT_CAPTURE_CADENCE_LADDER_V2[..],
        &BOOT_CAPTURE_ANALOG_LADDER_V2[..],
        &BOOT_CAPTURE_MENU_LADDER_V2[..],
    ] {
        let should_try_tail = best.is_none_or(|score| score.outside_all_mappings > 0);
        if !should_try_tail || run_rungs(tail, &mut best) {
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
        |receipt| capture_preparation_score(&detailed, receipt),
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
    use fn64_discover::boot_capture::{
        BOOT_CAPTURE_LADDER_V2, BOOT_CAPTURE_RECEIPT_SCHEMA_V1, BOOT_CAPTURE_RECEIPT_SCHEMA_V2,
    };

    fn receipt(config: BootCaptureConfigV1) -> Result<BootCaptureReceiptV1, String> {
        let schema = if config.requires_v2_receipt() {
            BOOT_CAPTURE_RECEIPT_SCHEMA_V2
        } else {
            BOOT_CAPTURE_RECEIPT_SCHEMA_V1
        };
        Ok(BootCaptureReceiptV1 {
            schema: schema.to_owned(),
            normalized_rom_sha256: String::new(),
            instruction_budget: config.instruction_budget,
            retired_instructions: 1,
            rsp_launch_policy: config.rsp_launch_policy,
            rsp_modeled_tasks: u32::from(!config.rsp_launch_policy.is_stop_at_first_launch()),
            input_schedule: config.input_schedule,
            vi_cadence: config.vi_cadence,
            superseded_banks: 0,
            deterministic_runs: 2,
            banks: Vec::new(),
        })
    }

    fn score(unsupported_destinations: u64, outside_all_mappings: u64) -> CapturePreparationScore {
        CapturePreparationScore {
            unsupported_destinations,
            outside_all_mappings,
        }
    }

    #[test]
    fn a_later_zero_wins_and_stops_capture() {
        let mut scores = [score(1, 1), score(2, 2), score(0, 0)].into_iter();
        let result = select(receipt, |_| Ok(scores.next().unwrap()));
        assert_eq!(result.attempts.len(), 3);
        assert_eq!(
            result.selected,
            Some((2, receipt(BOOT_CAPTURE_LADDER_V1[2]).unwrap()))
        );
    }

    #[test]
    fn first_zero_does_no_extra_work() {
        let result = select(receipt, |_| Ok(score(0, 0)));
        assert_eq!(result.attempts.len(), 1);
        assert_eq!(result.selected.unwrap().0, 0);
    }

    #[test]
    fn neutral_without_outside_all_mappings_skips_scripted_rungs() {
        let mut scores = [score(4, 0), score(2, 0), score(2, 0), score(3, 0)].into_iter();
        let result = select(receipt, |_| Ok(scores.next().unwrap()));
        assert_eq!(result.attempts.len(), BOOT_CAPTURE_LADDER_V1.len());
        assert_eq!(
            result.selected,
            Some((1, receipt(BOOT_CAPTURE_LADDER_V1[1]).unwrap()))
        );
    }

    #[test]
    fn scripted_rungs_run_when_neutral_leaves_outside_all_mappings_and_can_win() {
        let mut scores = [
            score(4, 4),
            score(2, 2),
            score(2, 2),
            score(3, 3),
            score(0, 0),
        ]
        .into_iter();
        let result = select(receipt, |_| Ok(scores.next().unwrap()));
        assert_eq!(result.attempts.len(), 5);
        assert_eq!(
            result.selected,
            Some((4, receipt(BOOT_CAPTURE_LADDER_V2[4]).unwrap()))
        );
        assert_eq!(
            result.attempts[4].input_schedule,
            BootInputScheduleV1::TitleAdvanceV1
        );
    }

    #[test]
    fn cadence_rungs_run_only_after_neutral_and_scripted_leave_outside_all_mappings() {
        // Rung 6 (`Neutral`, `Realistic250k`) wins and stops before rung 7.
        let mut scores = [
            score(4, 4),
            score(2, 2),
            score(2, 2),
            score(3, 3),
            score(2, 2),
            score(1, 1),
            score(0, 0),
        ]
        .into_iter();
        let result = select(receipt, |_| Ok(scores.next().unwrap()));
        assert_eq!(result.attempts.len(), 7);
        assert_eq!(
            result.selected,
            Some((6, receipt(BOOT_CAPTURE_LADDER_V2[6]).unwrap()))
        );
        let winner = &result.attempts[6];
        assert_eq!(
            (winner.input_schedule, winner.vi_cadence, winner.instruction_budget),
            (
                BootInputScheduleV1::Neutral,
                BootCaptureViCadenceV2::Realistic250k,
                200_000_000
            )
        );
        assert_eq!(
            result.selected.as_ref().unwrap().1.schema,
            BOOT_CAPTURE_RECEIPT_SCHEMA_V2
        );
        let wire = serde_json::to_value(&result.attempts).unwrap();
        assert!(wire[5].get("vi_cadence").is_none());
        assert_eq!(wire[6]["vi_cadence"], "realistic250k");
        assert!(wire[6].get("input_schedule").is_none());

        // Every capture refused: all rungs run, in ladder order.
        let mut seen = Vec::new();
        let refused = select(
            |cfg| {
                seen.push(cfg);
                Err("capture".into())
            },
            |_| unreachable!("a refused capture is never prepared"),
        );
        assert!(refused.selected.is_none());
        assert_eq!(seen, BOOT_CAPTURE_LADDER_V2);
        let last = refused.attempts.last().unwrap();
        assert_eq!(
            (last.input_schedule, last.vi_cadence),
            (
                BootInputScheduleV1::MenuNavigateV1,
                BootCaptureViCadenceV2::Realistic250k
            )
        );

        // A scripted rung that clears every `OutsideAllMappings` target ends
        // the search without a cadence rung, even with other blockers left.
        let mut scores = [
            score(4, 4),
            score(4, 4),
            score(4, 4),
            score(4, 4),
            score(3, 0),
            score(5, 5),
        ]
        .into_iter();
        let stopped = select(receipt, |_| Ok(scores.next().unwrap()));
        assert_eq!(stopped.attempts.len(), 6);
        assert_eq!(stopped.selected.unwrap().0, 4);
    }

    #[test]
    fn menu_navigation_only_runs_after_unresolved_analog_attempt() {
        for (index, &cfg) in BOOT_CAPTURE_MENU_LADDER_V2.iter().enumerate() {
            let result = select(receipt, |r| {
                Ok(if r.input_schedule == cfg.input_schedule {
                    score(0, 0)
                } else {
                    score(1, 1)
                })
            });
            assert_eq!(result.attempts.len(), 10 + index);
            assert_eq!(result.selected, Some((9 + index, receipt(cfg).unwrap())));
        }
        let mut count = 0;
        let result = select(receipt, |_| {
            count += 1;
            Ok(if count == 9 { score(1, 0) } else { score(2, 2) })
        });
        assert_eq!(result.attempts.len(), 9);
    }

    #[test]
    fn async_graphics_analog_menu_only_runs_after_unresolved_cadence_rungs() {
        let result = select(receipt, |r| {
            Ok(
                if r.rsp_launch_policy == RspLaunchPolicyV1::AsyncGraphicsV1 {
                    score(0, 0)
                } else {
                    score(2, 2)
                },
            )
        });
        assert_eq!(
            result.selected,
            Some((8, receipt(BOOT_CAPTURE_ANALOG_LADDER_V2[0]).unwrap()))
        );
        let wire = serde_json::to_value(&result.attempts[8]).unwrap();
        assert_eq!(wire["input_schedule"], "analog_menu_v1");
        assert_eq!(wire["rsp_launch_policy"], "async_graphics_v1");
        let stopped = select(receipt, |r| {
            Ok(if r.vi_cadence.is_legacy() {
                score(2, 2)
            } else {
                score(1, 0)
            })
        });
        assert_eq!(stopped.attempts.len(), 8);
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
                    Ok(score(1, 0))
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
        let mut scores = [
            score(4, 4),
            score(2, 2),
            score(2, 2),
            score(3, 3),
            score(2, 2),
            score(5, 5),
            score(2, 2),
            score(6, 6),
            score(2, 2),
            score(2, 2),
            score(2, 2),
        ]
        .into_iter();
        let result = select(receipt, |_| Ok(scores.next().unwrap()));
        assert_eq!(result.attempts.len(), BOOT_CAPTURE_LADDER_V2.len());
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
        assert_eq!(result.attempts.len(), BOOT_CAPTURE_LADDER_V2.len());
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
                let count = u64::from(
                    r.instruction_budget == BOOT_CAPTURE_LADDER_V1[0].instruction_budget,
                );
                Ok(score(count, count))
            },
        );
        publish(&path, &result).unwrap();
        let other = select(receipt, |_| Ok(score(0, 0)));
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
