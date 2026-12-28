//! Recompile-time deterministic two-run early-boot capture CLI (`#765`).
//!
//! Usage:
//!   `fn64-discover boot-capture --rom <path> --output <receipt.json> [--max-instructions <N>] [--rsp-tasks stop|model|async-graphics-v1] [--input-schedule neutral|title_advance_v1|analog_menu_v1|menu_confirm_v1|menu_navigate_v1] [--vi-cadence legacy33600|realistic250k]`
//!   `fn64-discover boot-capture --rom <path> --output <receipt.json> --ladder`
//!
//! `--ladder` tries `BOOT_CAPTURE_LADDER_V2` (all V1 neutral rungs first, then
//! title advance, realistic cadence, analog and longer menu attempts) in
//! order and keeps the first receipt; `--rsp-tasks model` enables the
//! capture-only RSP task model.

use fn64_discover::boot_capture::{
    run_boot_capture_ladder, run_deterministic_boot_capture, BootCaptureConfigV1,
    BootCaptureReceiptV1, BootCaptureViCadenceV2, BootInputScheduleV1, RspLaunchPolicyV1,
    BOOT_CAPTURE_LADDER_V2, DEFAULT_BOOT_CAPTURE_INSTRUCTION_BUDGET,
};
use fn64_discover::normalize;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

const MAX_ROM_BYTES: u64 = 128 * 1024 * 1024;
const USAGE: &str = "usage: fn64-discover boot-capture --rom <path> --output <receipt.json> \
     ([--max-instructions <N>] [--rsp-tasks stop|model|async-graphics-v1] [--input-schedule neutral|title_advance_v1|analog_menu_v1|menu_confirm_v1|menu_navigate_v1] \
     [--vi-cadence legacy33600|realistic250k] | --ladder)";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureAttempts {
    Single(BootCaptureConfigV1),
    Ladder,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BootCaptureCliArgs {
    rom: PathBuf,
    output: PathBuf,
    attempts: CaptureAttempts,
}

pub fn run(args: Vec<OsString>) -> Result<(), crate::CommandError> {
    let summary =
        run_impl(args).map_err(|error| crate::CommandError::Message(format!("boot-capture: {error}")))?;
    print!("{summary}");
    Ok(())
}

fn ensure_distinct_output_path(rom: &Path, output: &Path) -> Result<(), String> {
    if rom == output {
        return Err(format!(
            "--output {} must not alias --rom {}",
            output.display(),
            rom.display()
        ));
    }
    if let (Ok(rom_canon), Ok(out_canon)) =
        (std::fs::canonicalize(rom), std::fs::canonicalize(output))
    {
        if rom_canon == out_canon {
            return Err(format!(
                "--output {} resolves to --rom {}",
                output.display(),
                rom.display()
            ));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if let (Ok(rom_meta), Ok(out_meta)) = (std::fs::metadata(rom), std::fs::metadata(output)) {
            if rom_meta.dev() == out_meta.dev() && rom_meta.ino() == out_meta.ino() {
                return Err(format!(
                    "--output {} refers to the same file as --rom {}",
                    output.display(),
                    rom.display()
                ));
            }
        }
    }
    Ok(())
}

fn run_impl(args: Vec<OsString>) -> Result<String, String> {
    let parsed = parse_args(args)?;
    ensure_distinct_output_path(&parsed.rom, &parsed.output)?;
    let rom_bytes = read_rom_bounded(&parsed.rom)?;
    let rom = normalize(&rom_bytes).map_err(|error| format!("normalizing ROM: {error:?}"))?;
    let receipt = match parsed.attempts {
        CaptureAttempts::Single(config) => run_deterministic_boot_capture(&rom, config),
        CaptureAttempts::Ladder => run_boot_capture_ladder(&rom, &BOOT_CAPTURE_LADDER_V2),
    }
    .map_err(|error| error.to_string())?;

    let mut serialized = serde_json::to_string_pretty(&receipt)
        .map_err(|error| format!("serializing boot-capture receipt: {error}"))?;
    serialized.push('\n');
    std::fs::write(&parsed.output, serialized)
        .map_err(|error| format!("writing boot-capture receipt {}: {error}", parsed.output.display()))?;

    Ok(format_summary(&receipt))
}

fn parse_args(args: Vec<OsString>) -> Result<BootCaptureCliArgs, String> {
    let mut iter = args.into_iter();
    let mut rom: Option<PathBuf> = None;
    let mut output: Option<PathBuf> = None;
    let mut max_instructions: Option<u32> = None;
    let mut rsp_tasks: Option<RspLaunchPolicyV1> = None;
    let mut input_schedule: Option<BootInputScheduleV1> = None;
    let mut vi_cadence: Option<BootCaptureViCadenceV2> = None;
    let mut ladder = false;

    while let Some(arg) = iter.next() {
        let flag = arg
            .to_str()
            .ok_or_else(|| format!("argument is not valid UTF-8 ({USAGE})"))?;
        match flag {
            "--rom" => {
                if rom.is_some() {
                    return Err(format!("duplicate --rom flag ({USAGE})"));
                }
                let value = iter
                    .next()
                    .ok_or_else(|| format!("missing value for --rom ({USAGE})"))?;
                if value.is_empty() {
                    return Err(format!("--rom path must not be empty ({USAGE})"));
                }
                rom = Some(PathBuf::from(value));
            }
            "--output" => {
                if output.is_some() {
                    return Err(format!("duplicate --output flag ({USAGE})"));
                }
                let value = iter
                    .next()
                    .ok_or_else(|| format!("missing value for --output ({USAGE})"))?;
                if value.is_empty() {
                    return Err(format!("--output path must not be empty ({USAGE})"));
                }
                output = Some(PathBuf::from(value));
            }
            "--max-instructions" => {
                if max_instructions.is_some() {
                    return Err(format!("duplicate --max-instructions flag ({USAGE})"));
                }
                let raw_val = iter
                    .next()
                    .ok_or_else(|| format!("missing value for --max-instructions ({USAGE})"))?;
                let text = raw_val
                    .to_str()
                    .ok_or_else(|| format!("--max-instructions is not valid UTF-8 ({USAGE})"))?;
                let parsed = text.parse::<u32>().map_err(|error| {
                    format!("invalid --max-instructions {text:?}: {error} ({USAGE})")
                })?;
                if parsed == 0 {
                    return Err(format!("--max-instructions must be >= 1 ({USAGE})"));
                }
                max_instructions = Some(parsed);
            }
            "--rsp-tasks" => {
                if rsp_tasks.is_some() {
                    return Err(format!("duplicate --rsp-tasks flag ({USAGE})"));
                }
                let raw_val = iter
                    .next()
                    .ok_or_else(|| format!("missing value for --rsp-tasks ({USAGE})"))?;
                rsp_tasks = Some(match raw_val.to_str() {
                    Some("stop") => RspLaunchPolicyV1::StopAtFirstLaunch,
                    Some("model") => RspLaunchPolicyV1::CompleteModeledTasks,
                    Some("async-graphics-v1") => RspLaunchPolicyV1::AsyncGraphicsV1,
                    _ => {
                        return Err(format!(
                            "--rsp-tasks must be stop, model or async-graphics-v1 ({USAGE})"
                        ))
                    }
                });
            }
            "--input-schedule" => {
                if input_schedule.is_some() {
                    return Err(format!("duplicate --input-schedule flag ({USAGE})"));
                }
                let raw_val = iter
                    .next()
                    .ok_or_else(|| format!("missing value for --input-schedule ({USAGE})"))?;
                input_schedule = Some(match raw_val.to_str() {
                    Some("neutral") => BootInputScheduleV1::Neutral,
                    Some("analog_menu_v1" | "analog-menu-v1") => BootInputScheduleV1::AnalogMenuV1,
                    Some("title_advance_v1" | "title-advance-v1") => {
                        BootInputScheduleV1::TitleAdvanceV1
                    }
                    Some("menu_navigate_v1" | "menu-navigate-v1") => {
                        BootInputScheduleV1::MenuNavigateV1
                    }
                    Some("menu_confirm_v1" | "menu-confirm-v1") => {
                        BootInputScheduleV1::MenuConfirmV1
                    }
                    _ => {
                        return Err(format!(
                            "--input-schedule must be neutral, title_advance_v1, analog_menu_v1, menu_confirm_v1 or menu_navigate_v1 ({USAGE})"
                        ));
                    }
                });
            }
            "--vi-cadence" => {
                if vi_cadence.is_some() {
                    return Err(format!("duplicate --vi-cadence flag ({USAGE})"));
                }
                let raw_val = iter
                    .next()
                    .ok_or_else(|| format!("missing value for --vi-cadence ({USAGE})"))?;
                vi_cadence = Some(match raw_val.to_str() {
                    Some("legacy33600") => BootCaptureViCadenceV2::Legacy33600,
                    Some("realistic250k") => BootCaptureViCadenceV2::Realistic250k,
                    _ => {
                        return Err(format!(
                            "--vi-cadence must be legacy33600 or realistic250k ({USAGE})"
                        ));
                    }
                });
            }
            "--ladder" => {
                if ladder {
                    return Err(format!("duplicate --ladder flag ({USAGE})"));
                }
                ladder = true;
            }
            _ => {
                return Err(format!("unrecognized argument {flag:?} ({USAGE})"));
            }
        }
    }

    let rom = rom.ok_or_else(|| format!("missing required --rom <path> ({USAGE})"))?;
    let output = output.ok_or_else(|| format!("missing required --output <receipt.json> ({USAGE})"))?;
    let attempts = if ladder {
        if max_instructions.is_some()
            || rsp_tasks.is_some()
            || input_schedule.is_some()
            || vi_cadence.is_some()
        {
            return Err(format!(
                "--ladder fixes its own budgets, RSP policy, input schedule, and VI cadence; drop --max-instructions/--rsp-tasks/--input-schedule/--vi-cadence ({USAGE})"
            ));
        }
        CaptureAttempts::Ladder
    } else {
        CaptureAttempts::Single(BootCaptureConfigV1 {
            instruction_budget: max_instructions.unwrap_or(DEFAULT_BOOT_CAPTURE_INSTRUCTION_BUDGET),
            rsp_launch_policy: rsp_tasks.unwrap_or_default(),
            input_schedule: input_schedule.unwrap_or_default(),
            vi_cadence: vi_cadence.unwrap_or_default(),
        })
    };
    Ok(BootCaptureCliArgs {
        rom,
        output,
        attempts,
    })
}

pub(super) fn read_rom_bounded(path: &Path) -> Result<Vec<u8>, String> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|error| format!("inspecting ROM {}: {error}", path.display()))?;
    if !metadata.file_type().is_file() {
        return Err(format!("ROM is not a regular file: {}", path.display()));
    }
    if metadata.len() > MAX_ROM_BYTES {
        return Err(format!("ROM exceeds {MAX_ROM_BYTES} bytes"));
    }
    let bytes =
        std::fs::read(path).map_err(|error| format!("reading ROM {}: {error}", path.display()))?;
    if bytes.len() as u64 > MAX_ROM_BYTES {
        return Err(format!("ROM grew beyond {MAX_ROM_BYTES} bytes while reading"));
    }
    Ok(bytes)
}

fn format_summary(receipt: &BootCaptureReceiptV1) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let mut schedule_suffix = if receipt.input_schedule.is_neutral() {
        String::new()
    } else {
        format!(" input_schedule={:?}", receipt.input_schedule)
    };
    if !receipt.vi_cadence.is_legacy() {
        write!(schedule_suffix, " vi_cadence={:?}", receipt.vi_cadence)
            .expect("formatting cadence suffix");
    }
    writeln!(
        out,
        "boot-capture: schema={} deterministic_runs={} instruction_budget={} rsp_launch_policy={:?} rsp_modeled_tasks={}{} retired_instructions={} captured_banks={}",
        receipt.schema,
        receipt.deterministic_runs,
        receipt.instruction_budget,
        receipt.rsp_launch_policy,
        receipt.rsp_modeled_tasks,
        schedule_suffix,
        receipt.retired_instructions,
        receipt.banks.len(),
    )
    .expect("formatting summary header");
    for bank in &receipt.banks {
        writeln!(
            out,
            "  bank={} va=[{:#010x},{:#010x}) physical_start={:#010x} bytes={} seed_roots={} sha256={}",
            bank.bank,
            bank.va_start,
            bank.va_end,
            bank.physical_start,
            bank.bytes.len(),
            bank.seed_roots.len(),
            bank.bytes_sha256,
        )
        .expect("formatting bank summary line");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_discover::boot_capture::{validate_boot_capture_receipt, BOOT_CAPTURE_RECEIPT_SCHEMA_V1};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn os_args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    fn put_u32(buf: &mut [u8], offset: usize, word: u32) {
        buf[offset..offset + 4].copy_from_slice(&word.to_be_bytes());
    }

    fn synthetic_compressed_rom_bytes() -> Vec<u8> {
        const XOR_KEY: u8 = 0x5a;
        let payload_words: [u32; 3] = [
            0x2402_002a, // addiu $v0, $zero, 42
            0x03e0_0008, // jr $ra
            0x0000_0000, // nop
        ];
        let payload_bytes: Vec<u8> = payload_words.iter().flat_map(|w| w.to_be_bytes()).collect();
        let mut compressed = Vec::new();
        // LBU reaches only the first halfword of a cartridge word.
        for &byte in &payload_bytes {
            compressed.push(1u8);
            compressed.push(byte ^ XOR_KEY);
            compressed.extend([0xee; 2]);
        }
        compressed.push(0u8);
        while !compressed.len().is_multiple_of(4) {
            compressed.push(0u8);
        }

        let boot_words: [u32; 19] = [
            0x3c04_b000, // lui   $a0, 0xb000
            0x3484_2000, // ori   $a0, $a0, 0x2000
            0x3c05_8020, // lui   $a1, 0x8020
            0x9088_0000, // loop: lbu $t0, 0($a0)
            0x1100_000a, // beq   $t0, $zero, done
            0x0000_0000, // nop
            0x9089_0001, // lbu   $t1, 1($a0)
            0x3929_005a, // xori  $t1, $t1, 0x005a
            0x2484_0004, // addiu $a0, $a0, 4
            0xa0a9_0000, // inner: sb $t1, 0($a1)
            0x2508_ffff, // addiu $t0, $t0, -1
            0x1500_fffd, // bne   $t0, $zero, inner
            0x24a5_0001, // addiu $a1, $a1, 1
            0x0800_0103, // j     0x8000_040c (loop)
            0x0000_0000, // nop
            0xbcb0_fffc, // done: cache 0x10, -4($a1)
            0x0808_0000, // j     0x8020_0000
            0x0000_0000, // nop
            0x0000_0000,
        ];

        let mut raw = vec![0u8; 0x3000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, 0x8000_0400);
        for (idx, &word) in boot_words.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + idx * 4, word);
        }
        raw[0x2000..0x2000 + compressed.len()].copy_from_slice(&compressed);
        raw
    }

    #[test]
    fn async_graphics_cli_matches_analog_menu_rung() {
        let args = parse_args(os_args(&[
            "--rom",
            "in.z64",
            "--output",
            "out.json",
            "--rsp-tasks",
            "async-graphics-v1",
            "--input-schedule",
            "analog_menu_v1",
            "--max-instructions",
            "420000000",
        ]))
        .unwrap();
        assert_eq!(
            args.attempts,
            CaptureAttempts::Single(BOOT_CAPTURE_LADDER_V2[8])
        );
    }

    #[test]
    fn parse_args_validates_required_optional_and_duplicate_flags() {
        let defaults = parse_args(os_args(&["--rom", "in.z64", "--output", "out.json"])).unwrap();
        assert_eq!(defaults.rom, PathBuf::from("in.z64"));
        assert_eq!(defaults.output, PathBuf::from("out.json"));
        assert_eq!(
            defaults.attempts,
            CaptureAttempts::Single(BootCaptureConfigV1::stop_at_first_launch(
                DEFAULT_BOOT_CAPTURE_INSTRUCTION_BUDGET
            ))
        );

        let custom = parse_args(os_args(&[
            "--rom",
            "in.z64",
            "--output",
            "out.json",
            "--max-instructions",
            "4096",
        ]))
        .unwrap();
        assert_eq!(
            custom.attempts,
            CaptureAttempts::Single(BootCaptureConfigV1::stop_at_first_launch(4096))
        );

        let model = parse_args(os_args(&[
            "--rom", "in.z64", "--output", "out.json", "--rsp-tasks", "model",
        ]))
        .unwrap();
        assert_eq!(
            model.attempts,
            CaptureAttempts::Single(BootCaptureConfigV1::complete_modeled_tasks(
                DEFAULT_BOOT_CAPTURE_INSTRUCTION_BUDGET
            ))
        );
        let scripted = parse_args(os_args(&[
            "--rom",
            "in.z64",
            "--output",
            "out.json",
            "--rsp-tasks",
            "model",
            "--input-schedule",
            "title_advance_v1",
        ]))
        .unwrap();
        assert_eq!(
            scripted.attempts,
            CaptureAttempts::Single(
                BootCaptureConfigV1::complete_modeled_tasks(
                    DEFAULT_BOOT_CAPTURE_INSTRUCTION_BUDGET
                )
                .with_input_schedule(BootInputScheduleV1::TitleAdvanceV1)
            )
        );
        let cadenced = parse_args(os_args(&[
            "--rom",
            "in.z64",
            "--output",
            "out.json",
            "--rsp-tasks",
            "model",
            "--vi-cadence",
            "realistic250k",
        ]))
        .unwrap();
        assert_eq!(
            cadenced.attempts,
            CaptureAttempts::Single(
                BootCaptureConfigV1::complete_modeled_tasks(
                    DEFAULT_BOOT_CAPTURE_INSTRUCTION_BUDGET
                )
                .with_vi_cadence(BootCaptureViCadenceV2::Realistic250k)
            )
        );
        let explicit_legacy = parse_args(os_args(&[
            "--rom",
            "in.z64",
            "--output",
            "out.json",
            "--vi-cadence",
            "legacy33600",
        ]))
        .unwrap();
        assert_eq!(
            explicit_legacy.attempts,
            CaptureAttempts::Single(BootCaptureConfigV1::default())
        );
        let ladder =
            parse_args(os_args(&["--rom", "in.z64", "--output", "out.json", "--ladder"])).unwrap();
        assert_eq!(ladder.attempts, CaptureAttempts::Ladder);
        for bad in [
            &["--rsp-tasks", "maybe"][..],
            &["--input-schedule", "arbitrary"][..],
            &["--ladder", "--max-instructions", "4096"][..],
            &["--ladder", "--rsp-tasks", "stop"][..],
            &["--ladder", "--input-schedule", "title_advance_v1"][..],
            &["--vi-cadence", "250000"][..],
            &["--vi-cadence", "realistic250k", "--vi-cadence", "realistic250k"][..],
            &["--ladder", "--vi-cadence", "realistic250k"][..],
            &["--ladder", "--ladder"][..],
        ] {
            let mut args = vec!["--rom", "in.z64", "--output", "out.json"];
            args.extend_from_slice(bad);
            assert!(parse_args(os_args(&args)).is_err(), "{bad:?} must be rejected");
        }

        assert!(parse_args(os_args(&["--output", "out.json"])).is_err());
        assert!(parse_args(os_args(&["--rom", "in.z64"])).is_err());
        assert!(parse_args(os_args(&[
            "--rom",
            "in.z64",
            "--output",
            "out.json",
            "--max-instructions",
            "0"
        ]))
        .is_err());
        assert!(parse_args(os_args(&[
            "--rom",
            "a.z64",
            "--rom",
            "b.z64",
            "--output",
            "out.json"
        ]))
        .is_err());
        assert!(parse_args(os_args(&[
            "--rom",
            "in.z64",
            "--output",
            "out.json",
            "--unknown"
        ]))
        .is_err());
    }

    #[test]
    fn cli_writes_verified_receipt_for_synthetic_compressed_rom() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fn64-boot-capture-cli-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let rom_path = dir.join("synthetic.z64");
        let receipt_path = dir.join("receipt.json");

        let raw_rom = synthetic_compressed_rom_bytes();
        std::fs::write(&rom_path, &raw_rom).unwrap();

        let summary = run_impl(vec![
            OsString::from("--rom"),
            rom_path.as_os_str().to_os_string(),
            OsString::from("--output"),
            receipt_path.as_os_str().to_os_string(),
            OsString::from("--max-instructions"),
            OsString::from("2048"),
        ])
        .unwrap();

        assert!(summary.contains("schema=fn64.boot-capture-receipt.v1"));
        assert!(summary.contains("deterministic_runs=2"));
        assert!(summary.contains("captured_banks=1"));
        assert!(summary.contains("bank=boot_capture_80200000"));

        // Output aliasing input ROM must be rejected before touching the ROM file.
        let alias_err = run_impl(vec![
            OsString::from("--rom"),
            rom_path.as_os_str().to_os_string(),
            OsString::from("--output"),
            rom_path.as_os_str().to_os_string(),
        ])
        .unwrap_err();
        assert!(alias_err.contains("must not alias") || alias_err.contains("resolves to"));
        assert_eq!(std::fs::read(&rom_path).unwrap(), raw_rom);

        #[cfg(unix)]
        {
            let hardlink_path = dir.join("synthetic-hardlink.z64");
            std::fs::hard_link(&rom_path, &hardlink_path).unwrap();
            let hardlink_err = run_impl(vec![
                OsString::from("--rom"),
                rom_path.as_os_str().to_os_string(),
                OsString::from("--output"),
                hardlink_path.as_os_str().to_os_string(),
            ])
            .unwrap_err();
            assert!(hardlink_err.contains("same file"));
            assert_eq!(std::fs::read(&rom_path).unwrap(), raw_rom);
        }
        assert!(
            !summary.contains(&dir.to_string_lossy().as_ref()),
            "CLI summary must stay path-free"
        );

        let receipt_json = std::fs::read_to_string(&receipt_path).unwrap();
        let receipt: BootCaptureReceiptV1 = serde_json::from_str(&receipt_json).unwrap();
        let normalized = normalize(&raw_rom).unwrap();
        validate_boot_capture_receipt(&receipt, &normalized).unwrap();
        assert_eq!(receipt.schema, BOOT_CAPTURE_RECEIPT_SCHEMA_V1);
        assert_eq!(receipt.banks.len(), 1);
        assert_eq!(receipt.banks[0].va_start, 0x8020_0000);
        assert_eq!(receipt.banks[0].va_end, 0x8020_000c);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
