//! Per-symbol host-binding matrix: run every recognizer independently.
//!
//! `probe_host_bindings` reports the production chain, which is a chain of `?`
//! and therefore names only the symbol it stopped at. It says nothing about
//! the roles behind that one, and on failure it prints the constant 15 -- the
//! symbol count, not a score. That has been misread as a score.
//!
//! This probe runs each recognizer standalone so nothing hides behind the
//! short-circuit, and distinguishes three outcomes that the chain conflates:
//! resolved, not-resolved (the recognizer ran and found nothing, or found
//! several), and not-reached (the recognizer never ran because it is only
//! reachable through an earlier stage's output).
//!
//! Every path prints both numerator and denominator.
//!
//! Usage:
//!     cargo run --release -p fn64-discover \
//!         --example probe_host_bindings_per_symbol -- <rom.z64> [more.z64 ...]
use fn64_discover::banks::{discover_boot_bank, BootBankDiscovery, BOOT_BANK};
use fn64_discover::facts::{Fact, FactDb};
use fn64_discover::host_bindings::{
    discover_flash_host_bindings, discover_pi_start_dma_host_binding,
    discover_programmed_io_host_bindings, discover_stop_thread_host_binding,
    discover_stop_timer_host_binding,
    probe_wm_block_runtime_host_bindings, HostBinding, HostBindingDiscoveryError,
    HostBindingProbeOutcome, HostBindingSymbol, FLASH_HOST_SYMBOLS, LEGACY_PI_HOST_SYMBOLS,
    PROGRAMMED_IO_HOST_SYMBOLS, WM_BLOCK_RUNTIME_HOST_SYMBOLS,
};

/// The nine roles the earlier published matrix scored, kept as a named subset
/// so this probe's numbers stay comparable to the figures already on record.
const LEGACY_NINE: [HostBindingSymbol; 9] = [
    HostBindingSymbol::OsCreateMesgQueue,
    HostBindingSymbol::OsEPiStartDma,
    HostBindingSymbol::OsGetThreadPri,
    HostBindingSymbol::OsSendMesg,
    HostBindingSymbol::OsSetEventMesg,
    HostBindingSymbol::OsSetThreadPri,
    HostBindingSymbol::OsStartThread,
    HostBindingSymbol::OsSiDeviceBusy,
    HostBindingSymbol::OsSetTimer,
];

fn symbol_name(symbol: HostBindingSymbol) -> &'static str {
    match symbol {
        HostBindingSymbol::OsCreateMesgQueue => "osCreateMesgQueue",
        HostBindingSymbol::OsCreateThread => "osCreateThread",
        HostBindingSymbol::OsDriveRomInit => "osDriveRomInit",
        HostBindingSymbol::OsEPiStartDma => "osEPiStartDma",
        HostBindingSymbol::OsGetThreadPri => "osGetThreadPri",
        HostBindingSymbol::OsPiStartDma => "osPiStartDma",
        HostBindingSymbol::OsRecvMesg => "osRecvMesg",
        HostBindingSymbol::OsSendMesg => "osSendMesg",
        HostBindingSymbol::OsSetEventMesg => "osSetEventMesg",
        HostBindingSymbol::OsSiDeviceBusy => "__osSiDeviceBusy",
        HostBindingSymbol::OsSetThreadPri => "osSetThreadPri",
        HostBindingSymbol::OsSetTimer => "osSetTimer",
        HostBindingSymbol::OsSpTaskLoad => "osSpTaskLoad",
        HostBindingSymbol::OsSpTaskStartGo => "osSpTaskStartGo",
        HostBindingSymbol::OsSpTaskYield => "osSpTaskYield",
        HostBindingSymbol::OsSpTaskYielded => "osSpTaskYielded",
        HostBindingSymbol::OsStartThread => "osStartThread",
        HostBindingSymbol::OsStopThread => "osStopThread",
        HostBindingSymbol::OsEPiWriteIo => "osEPiWriteIo",
        HostBindingSymbol::OsEPiReadIo => "osEPiReadIo",
        HostBindingSymbol::OsFlashInit => "osFlashInit",
        HostBindingSymbol::OsFlashReadId => "osFlashReadId",
        HostBindingSymbol::OsFlashReadStatus => "osFlashReadStatus",
        HostBindingSymbol::OsFlashClearStatus => "osFlashClearStatus",
        HostBindingSymbol::OsFlashAllErase => "osFlashAllErase",
        HostBindingSymbol::OsFlashSectorErase => "osFlashSectorErase",
        HostBindingSymbol::OsFlashWriteBuffer => "osFlashWriteBuffer",
        HostBindingSymbol::OsFlashWriteArray => "osFlashWriteArray",
        HostBindingSymbol::OsFlashReadArray => "osFlashReadArray",
        HostBindingSymbol::OsStopTimer => "osStopTimer",
    }
}

fn cell(outcome: &HostBindingProbeOutcome) -> String {
    match outcome {
        HostBindingProbeOutcome::Resolved { vram } => format!("1 @{vram:08x}"),
        HostBindingProbeOutcome::Absent => "0 absent".to_string(),
        HostBindingProbeOutcome::Ambiguous { candidates } => {
            format!("0 ambiguous({})", candidates.len())
        }
        HostBindingProbeOutcome::Failed { detail } => format!("0 failed({detail})"),
        HostBindingProbeOutcome::NotReached { needs } => format!("- not-reached(needs {needs})"),
    }
}

struct ProbedRom {
    label: String,
    va_start: u32,
    pi: HostBindingProbeOutcome,
    stop_thread: HostBindingProbeOutcome,
    stop_timer: HostBindingProbeOutcome,
    programmed_io: Vec<(HostBindingSymbol, HostBindingProbeOutcome)>,
    flash: Vec<(HostBindingSymbol, HostBindingProbeOutcome)>,
    outcomes: Vec<(HostBindingSymbol, HostBindingProbeOutcome)>,
}

fn binding_outcomes(
    symbols: &[HostBindingSymbol],
    bindings: &[HostBinding],
) -> Vec<(HostBindingSymbol, HostBindingProbeOutcome)> {
    symbols
        .iter()
        .map(|&symbol| {
            let outcome = bindings
                .iter()
                .find(|binding| binding.symbol == symbol)
                .map_or(HostBindingProbeOutcome::Absent, |binding| {
                    HostBindingProbeOutcome::Resolved { vram: binding.vram }
                });
            (symbol, outcome)
        })
        .collect()
}

fn optional_outcome(
    result: Result<Option<HostBinding>, HostBindingDiscoveryError>,
) -> HostBindingProbeOutcome {
    match result {
        Ok(Some(binding)) => HostBindingProbeOutcome::Resolved { vram: binding.vram },
        Ok(None) => HostBindingProbeOutcome::Absent,
        Err(HostBindingDiscoveryError::NonUniqueSemanticMatch { candidates, .. }) => {
            HostBindingProbeOutcome::Ambiguous { candidates }
        }
        Err(error) => HostBindingProbeOutcome::Failed {
            detail: format!("{error:?}"),
        },
    }
}

fn main() {
    let paths = std::env::args().skip(1).collect::<Vec<_>>();
    if paths.is_empty() {
        eprintln!("usage: <rom.z64> [more.z64 ...]");
        std::process::exit(2);
    }

    let mut probed = Vec::new();
    for path in &paths {
        let label = std::path::Path::new(path)
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.clone());
        let Ok(bytes) = std::fs::read(path) else {
            println!("{label}\tREAD_FAILED\t{path}");
            continue;
        };
        let Ok(rom) = fn64_discover::rom::normalize(&bytes) else {
            println!("{label}\tNORMALIZE_FAILED");
            continue;
        };
        let mut facts = FactDb::new();
        if let BootBankDiscovery::Open { reason } = discover_boot_bank(&rom, &mut facts) {
            println!("{label}\tBOOT_BANK_OPEN\t{reason:?}");
            continue;
        }
        let mappings = facts.proven_rom_mappings();
        let Some((rom_start, rom_end, va_start)) = mappings.iter().find_map(|fact| match fact {
            Fact::RomMapping {
                bank,
                rom_start,
                rom_end,
                va_start,
                ..
            } if bank == BOOT_BANK => Some((*rom_start as usize, *rom_end as usize, *va_start)),
            _ => None,
        }) else {
            println!("{label}\tBOOT_MAPPING_MISSING");
            continue;
        };
        let words = rom.bytes[rom_start..rom_end]
            .chunks_exact(4)
            .map(|word| u32::from_be_bytes(word.try_into().expect("four bytes")))
            .collect::<Vec<_>>();
        let outcomes = probe_wm_block_runtime_host_bindings(&words, va_start);
        let pio_bindings = discover_programmed_io_host_bindings(&words, va_start);
        let flash_bindings = discover_flash_host_bindings(&words, va_start, &pio_bindings);
        probed.push(ProbedRom {
            label,
            va_start,
            pi: optional_outcome(discover_pi_start_dma_host_binding(&words, va_start)),
            stop_thread: optional_outcome(discover_stop_thread_host_binding(&words, va_start)),
            stop_timer: optional_outcome(discover_stop_timer_host_binding(&words, va_start)),
            programmed_io: binding_outcomes(&PROGRAMMED_IO_HOST_SYMBOLS, &pio_bindings),
            flash: binding_outcomes(&FLASH_HOST_SYMBOLS, &flash_bindings),
            outcomes,
        });
    }

    if probed.is_empty() {
        return;
    }

    // Per-ROM detail.
    for rom in &probed {
        println!("== {} (boot VA {:08x}) ==", rom.label, rom.va_start);
        for (symbol, outcome) in &rom.outcomes {
            println!("  {:<18} {}", symbol_name(*symbol), cell(outcome));
        }
        for (symbol, outcome) in [
            (HostBindingSymbol::OsPiStartDma, &rom.pi),
            (HostBindingSymbol::OsStopThread, &rom.stop_thread),
            (HostBindingSymbol::OsStopTimer, &rom.stop_timer),
        ] {
            println!("  {:<18} {} (optional)", symbol_name(symbol), cell(outcome));
        }
        for (symbol, outcome) in rom.programmed_io.iter().chain(&rom.flash) {
            println!("  {:<18} {} (optional)", symbol_name(*symbol), cell(outcome));
        }
        let flash_resolved = rom.flash.iter().filter(|(_, o)| o.is_resolved()).count();
        let total_optional_resolved = [(&rom.pi), (&rom.stop_thread), (&rom.stop_timer)]
            .into_iter()
            .filter(|o| o.is_resolved())
            .count()
            + rom
                .programmed_io
                .iter()
                .chain(&rom.flash)
                .filter(|(_, o)| o.is_resolved())
                .count();
        let all = WM_BLOCK_RUNTIME_HOST_SYMBOLS.len();
        let evaluated = rom
            .outcomes
            .iter()
            .filter(|(_, outcome)| outcome.was_evaluated())
            .count();
        let resolved = rom
            .outcomes
            .iter()
            .filter(|(_, outcome)| outcome.is_resolved())
            .count();
        let legacy_resolved = rom
            .outcomes
            .iter()
            .filter(|(symbol, outcome)| LEGACY_NINE.contains(symbol) && outcome.is_resolved())
            .count();
        // Numerator and denominator on every path, always. A bare count here
        // is what got misread as a score once already.
        println!(
            "  -> resolved {resolved}/{all} of all roles; \
             {resolved}/{evaluated} of roles actually evaluated; \
             {legacy_resolved}/{} on the legacy nine; \
             {flash_resolved}/{} FlashRAM; \
             {} total bound (incl. optional)",
            LEGACY_NINE.len(),
            FLASH_HOST_SYMBOLS.len(),
            resolved + total_optional_resolved,
        );
        println!(
            "     (not-reached: {} -- never evaluated, NOT counted as absent)",
            all - evaluated
        );
        println!();
    }

    // Matrix across ROMs.
    println!(
        "== matrix (1 = resolved, 0 = recognizer ran and did not resolve, - = not reached) =="
    );
    print!("{:<18}", "symbol");
    for rom in &probed {
        print!(" | {:>14}", truncate(&rom.label, 14));
    }
    println!();
    for symbol in WM_BLOCK_RUNTIME_HOST_SYMBOLS
        .into_iter()
        .chain(LEGACY_PI_HOST_SYMBOLS)
        .chain([HostBindingSymbol::OsStopThread, HostBindingSymbol::OsStopTimer])
        .chain(PROGRAMMED_IO_HOST_SYMBOLS)
        .chain(FLASH_HOST_SYMBOLS)
    {
        print!("{:<18}", symbol_name(symbol));
        for rom in &probed {
            let mark = rom
                .outcomes
                .iter()
                .map(|(symbol, outcome)| (*symbol, outcome))
                .chain([
                    (HostBindingSymbol::OsPiStartDma, &rom.pi),
                    (HostBindingSymbol::OsStopThread, &rom.stop_thread),
                    (HostBindingSymbol::OsStopTimer, &rom.stop_timer),
                ])
                .chain(rom.programmed_io.iter().map(|(s, o)| (*s, o)))
                .chain(rom.flash.iter().map(|(s, o)| (*s, o)))
                .find(|(candidate, _)| *candidate == symbol)
                .map(|(_, outcome)| match outcome {
                    HostBindingProbeOutcome::Resolved { .. } => "1",
                    HostBindingProbeOutcome::NotReached { .. } => "-",
                    _ => "0",
                })
                .unwrap_or("?");
            print!(" | {mark:>14}");
        }
        println!();
    }

    for (title, subset) in [
        ("legacy 9", LEGACY_NINE.to_vec()),
        ("all 15", WM_BLOCK_RUNTIME_HOST_SYMBOLS.to_vec()),
    ] {
        print!("{:<18}", format!("{title}"));
        for rom in &probed {
            let resolved = rom
                .outcomes
                .iter()
                .filter(|(symbol, outcome)| subset.contains(symbol) && outcome.is_resolved())
                .count();
            print!(" | {:>14}", format!("{resolved}/{}", subset.len()));
        }
        println!();
    }
    print!("{:<18}", "evaluated only");
    for rom in &probed {
        let evaluated = rom
            .outcomes
            .iter()
            .filter(|(_, outcome)| outcome.was_evaluated())
            .count();
        let resolved = rom
            .outcomes
            .iter()
            .filter(|(_, outcome)| outcome.is_resolved())
            .count();
        print!(" | {:>14}", format!("{resolved}/{evaluated}"));
    }
    println!();
}

fn truncate(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        text.to_string()
    } else {
        text.chars().take(width).collect()
    }
}
