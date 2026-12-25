use fn64_discover::banks::{diagnose_boot_pi_dma_pairs, discover_boot_bank};
use fn64_discover::cold_sweep::COLD_ROM_MAX_INPUT_BYTES;
use fn64_discover::facts::FactDb;
use fn64_discover::{normalize, run_discovery_auto_detailed, DiscoveryStrategy};
use serde::Serialize;
use std::io::Read;

#[derive(clap::Args, Debug)]
pub struct Args {
    rom: std::path::PathBuf,
    /// Also run cold gate preparation, without emission or harness execution.
    #[arg(long)]
    cold_preparation: bool,
}

#[derive(Serialize)]
struct Diagnostic {
    #[serde(flatten)]
    pairing: fn64_discover::banks::BootPiDmaPairs,
    #[serde(skip_serializing_if = "Option::is_none")]
    cold: Option<ColdPreparation>,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum ColdPreparation {
    Prepared { strategy: DiscoveryStrategy, blocking_unsupported: u64 },
    Refused { strategy: DiscoveryStrategy },
}

pub fn run(args: Args) -> Result<(), crate::CommandError> {
    let kind = std::fs::symlink_metadata(&args.rom).map_err(|e| e.to_string())?.file_type();
    if !kind.is_file() {
        return Err("ROM input must be a regular file".into());
    }
    let file = std::fs::File::open(args.rom).map_err(|e| e.to_string())?;
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("ROM input must be a regular file".into());
    }
    let mut bytes = Vec::new();
    file.take(COLD_ROM_MAX_INPUT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > COLD_ROM_MAX_INPUT_BYTES {
        return Err("ROM exceeds the cold discovery limit".into());
    }
    let (rom, cold) = if args.cold_preparation {
        let detailed = run_discovery_auto_detailed(&bytes).map_err(|e| format!("ROM rejected: {e:?}"))?;
        let strategy = detailed.discovery.selected;
        let cold = match super::prepare_rom_recompile(
            &detailed.discovery.rom,
            detailed.discovery.facts,
            strategy,
            detailed.overlay_recovery.as_ref(),
            None,
        ) {
            Ok(prepared) => ColdPreparation::Prepared {
                strategy,
                blocking_unsupported: prepared.blocking_unsupported,
            },
            Err(_) => ColdPreparation::Refused { strategy },
        };
        (detailed.discovery.rom, Some(cold))
    } else {
        (normalize(&bytes).map_err(|e| format!("ROM rejected: {e:?}"))?, None)
    };
    let mut db = FactDb::new();
    let _boot = discover_boot_bank(&rom, &mut db);
    let report = Diagnostic {
        pairing: diagnose_boot_pi_dma_pairs(&rom, &db),
        cold,
    };
    let json = serde_json::to_string(&report).map_err(|e| e.to_string())?;
    println!("{json}");
    Ok(())
}
