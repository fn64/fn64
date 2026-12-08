//! Headless CLI entrypoint for `fn64-inspect`.
//!
//! Emits deterministic structured JSON to stdout for `dl-dump`, `tmem-dump`,
//! `rdram-watch`, and `scan-hooks` so AI agents and porting scripts can inspect
//! N64 display lists, TMEM loads, RDRAM watches, and camera/HUD hook candidates
//! without manual UI stepping.

use clap::{Parser, Subcommand, ValueEnum};
use fn64_inspect::{
    dump_display_list, dump_tmem_textures, inspect_rdram_watches, parse_u32_hex_or_dec, scan_hooks,
    DlMode, ProjectionCallRecord, RdramLayout, WatchSpec,
};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliLayout {
    WordNative,
    BigEndian,
}

impl From<CliLayout> for RdramLayout {
    fn from(v: CliLayout) -> Self {
        match v {
            CliLayout::WordNative => RdramLayout::WordNative,
            CliLayout::BigEndian => RdramLayout::BigEndian,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliDlMode {
    F3dex2,
    RawRdp,
}

impl From<CliDlMode> for DlMode {
    fn from(v: CliDlMode) -> Self {
        match v {
            CliDlMode::F3dex2 => DlMode::F3dex2,
            CliDlMode::RawRdp => DlMode::RawRdp,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "fn64-inspect",
    version,
    about = "Agent-accessible headless N64 display-list, TMEM, RDRAM-watch, and hook scanner"
)]
struct Cli {
    /// RDRAM snapshot byte layout (`word-native` matches fn64/N64Recomp; `big-endian` is flat N64 order).
    #[arg(long, value_enum, default_value_t = CliLayout::WordNative, global = true)]
    layout: CliLayout,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Walk an F3DEX2 display list or raw-RDP command buffer and emit structured JSON.
    DlDump {
        #[arg(long)]
        rdram: PathBuf,
        #[arg(long)]
        start: String,
        #[arg(long)]
        end: Option<String>,
        #[arg(long, value_enum, default_value_t = CliDlMode::F3dex2)]
        mode: CliDlMode,
    },
    /// Extract TMEM texture load descriptors and content digests from a display list.
    TmemDump {
        #[arg(long)]
        rdram: PathBuf,
        #[arg(long)]
        start: String,
        #[arg(long)]
        end: Option<String>,
        #[arg(long, value_enum, default_value_t = CliDlMode::F3dex2)]
        mode: CliDlMode,
    },
    /// Inspect or diff one or more RDRAM address ranges (`<ADDR>:<LEN>[:<LABEL>]`).
    RdramWatch {
        #[arg(long)]
        before: PathBuf,
        #[arg(long)]
        after: Option<PathBuf>,
        #[arg(long = "watch", required = true)]
        watches: Vec<String>,
    },
    /// Scan display list(s) and an optional projection call-trace for widescreen & HUD hook candidates.
    ScanHooks {
        #[arg(long)]
        rdram: PathBuf,
        #[arg(long = "dl")]
        dl_roots: Vec<String>,
        #[arg(long)]
        call_trace: Option<PathBuf>,
    },
}

fn run(cli: Cli) -> Result<String, Box<dyn std::error::Error>> {
    let layout: RdramLayout = cli.layout.into();
    match cli.command {
        Command::DlDump {
            rdram,
            start,
            end,
            mode,
        } => {
            let bytes = std::fs::read(&rdram)?;
            let start = parse_u32_hex_or_dec(&start)?;
            let end = end.as_deref().map(parse_u32_hex_or_dec).transpose()?;
            let report = dump_display_list(&bytes, start, end, mode.into(), layout)?;
            Ok(serde_json::to_string_pretty(&report)?)
        }
        Command::TmemDump {
            rdram,
            start,
            end,
            mode,
        } => {
            let bytes = std::fs::read(&rdram)?;
            let start = parse_u32_hex_or_dec(&start)?;
            let end = end.as_deref().map(parse_u32_hex_or_dec).transpose()?;
            let report = dump_tmem_textures(&bytes, start, end, mode.into(), layout)?;
            Ok(serde_json::to_string_pretty(&report)?)
        }
        Command::RdramWatch {
            before,
            after,
            watches,
        } => {
            let before_bytes = std::fs::read(&before)?;
            let after_bytes = after.as_deref().map(std::fs::read).transpose()?;
            let specs: Vec<WatchSpec> = watches
                .iter()
                .map(|raw| WatchSpec::parse(raw))
                .collect::<Result<_, _>>()?;
            let report =
                inspect_rdram_watches(&before_bytes, after_bytes.as_deref(), &specs, layout)?;
            Ok(serde_json::to_string_pretty(&report)?)
        }
        Command::ScanHooks {
            rdram,
            dl_roots,
            call_trace,
        } => {
            let bytes = std::fs::read(&rdram)?;
            let roots: Vec<u32> = dl_roots
                .iter()
                .map(|raw| parse_u32_hex_or_dec(raw))
                .collect::<Result<_, _>>()?;
            let calls: Vec<ProjectionCallRecord> = match call_trace {
                Some(path) => serde_json::from_str(&std::fs::read_to_string(path)?)?,
                None => Vec::new(),
            };
            let report = scan_hooks(&bytes, &roots, &calls, layout)?;
            Ok(serde_json::to_string_pretty(&report)?)
        }
    }
}

fn main() {
    let cli = Cli::parse();
    match run(cli) {
        Ok(json) => println!("{json}"),
        Err(err) => {
            eprintln!("fn64-inspect error: {err}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_subcommands_parse_and_emit_valid_json() {
        let dir = tempfile::tempdir().unwrap();
        let rdram_path = dir.path().join("rdram.bin");
        let mut rdram = vec![0u8; 0x4000];
        // Minimal F3DEX2 display list at 0x100: G_RDPFULLSYNC + G_ENDDL.
        rdram[0x100..0x104].copy_from_slice(&0xE900_0000u32.to_ne_bytes());
        rdram[0x108..0x10C].copy_from_slice(&0xDF00_0000u32.to_ne_bytes());
        std::fs::write(&rdram_path, &rdram).unwrap();

        let cli = Cli::parse_from([
            "fn64-inspect",
            "dl-dump",
            "--rdram",
            rdram_path.to_str().unwrap(),
            "--start",
            "0x100",
        ]);
        let json = run(cli).expect("dl-dump json");
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["schema"], "fn64.inspect.dl-dump.v1");
        assert_eq!(parsed["command_count"], 2);
        assert_eq!(parsed["commands"][0]["mnemonic"], "G_RDPFULLSYNC");
        assert_eq!(parsed["commands"][1]["mnemonic"], "G_ENDDL");
    }
}
