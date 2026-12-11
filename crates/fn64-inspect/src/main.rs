//! Headless CLI and MCP/JSON-RPC 2.0 server entrypoint for `fn64-inspect`.
//!
//! Emits deterministic structured JSON to stdout for `dl-dump`, `tmem-dump`,
//! `rdram-watch`, `rdram-diff`, `call-census`, and `scan-hooks`, and serves an
//! interactive MCP/JSON-RPC 2.0 bridge over stdio via `serve` so AI agents can
//! drive sessions programmatically to discover hooks and author `TitlePlugin`
//! profiles.

use clap::{Parser, Subcommand, ValueEnum};
use fn64_inspect::{
    compute_call_census, diff_call_census, diff_rdram_snapshots, dump_display_list,
    dump_tmem_textures, hex32, inspect_rdram_watches, parse_u32_hex_or_dec, scan_hooks,
    BundleSessionBackend, CallCensusOptions, CallEventRecord, CandidateSetFile, DiffPredicate,
    DlMode, InspectError, InspectSession, InspectSessionBackend, McpServer, ProjectionCallRecord,
    RdramDiffQuery, RdramDiffReport, RdramLayout, ScanValueType, StaticSnapshotBackend,
    SymbolEntry, WatchSpec, CANDIDATE_SET_SCHEMA_V1, DEFAULT_DIFF_LIMIT, RDRAM_DIFF_SCHEMA_V1,
};
use std::path::{Path, PathBuf};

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

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliScanValueType {
    U8,
    U16,
    U32,
    I16,
    I32,
    F32,
}

impl From<CliScanValueType> for ScanValueType {
    fn from(v: CliScanValueType) -> Self {
        match v {
            CliScanValueType::U8 => ScanValueType::U8,
            CliScanValueType::U16 => ScanValueType::U16,
            CliScanValueType::U32 => ScanValueType::U32,
            CliScanValueType::I16 => ScanValueType::I16,
            CliScanValueType::I32 => ScanValueType::I32,
            CliScanValueType::F32 => ScanValueType::F32,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliDiffPredicate {
    Changed,
    Unchanged,
    Increased,
    Decreased,
    Delta,
    Equals,
    InRange,
    BitmaskChanged,
}

#[derive(Debug, Parser)]
#[command(
    name = "fn64-inspect",
    version,
    about = "Agent-accessible headless N64 display-list, TMEM, RDRAM diff, call-census, hook scanner, and MCP/JSON-RPC bridge"
)]
struct Cli {
    /// RDRAM snapshot byte layout (`word-native` matches fn64/N64Recomp; `big-endian` is flat N64 order).
    #[arg(long, value_enum, global = true)]
    layout: Option<CliLayout>,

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
    /// Interactively diff two RDRAM snapshots using typed predicates and optional candidate narrowing.
    RdramDiff {
        #[arg(long)]
        before: PathBuf,
        #[arg(long)]
        after: PathBuf,
        /// Optional `<ADDR>:<LEN>` scan range (defaults to entire RDRAM at `0x80000000`).
        #[arg(long, conflicts_with = "candidates_in")]
        range: Option<String>,
        #[arg(long = "type", value_enum, default_value_t = CliScanValueType::U32)]
        value_type: CliScanValueType,
        #[arg(long, value_enum, default_value_t = CliDiffPredicate::Changed)]
        predicate: CliDiffPredicate,
        /// Target value for `--predicate equals`.
        #[arg(long)]
        value: Option<f64>,
        /// Target delta for `--predicate delta`.
        #[arg(long)]
        delta: Option<f64>,
        /// Inclusive lower bound for `--predicate in-range`.
        #[arg(long)]
        min: Option<f64>,
        /// Inclusive upper bound for `--predicate in-range`.
        #[arg(long)]
        max: Option<f64>,
        /// Tolerance for `--predicate equals` or `--predicate delta`.
        #[arg(long, default_value_t = 0.0)]
        tolerance: f64,
        /// Bitmask (hex or decimal) for `--predicate bitmask-changed`.
        #[arg(long)]
        mask: Option<String>,
        /// Optional JSON file (`--candidates-out` or untruncated `rdram-diff` report) whose matches are narrowed.
        #[arg(long, conflicts_with = "range")]
        candidates_in: Option<PathBuf>,
        /// Optional output path for the full lossless candidate address set (`fn64.inspect.candidate-set.v1`).
        #[arg(long)]
        candidates_out: Option<PathBuf>,
        #[arg(long, default_value_t = DEFAULT_DIFF_LIMIT)]
        limit: usize,
    },
    /// Compute a symbol/function call census (or differential census against `--compare-trace`).
    CallCensus {
        #[arg(long)]
        trace: PathBuf,
        #[arg(long)]
        compare_trace: Option<PathBuf>,
        #[arg(long)]
        symbols: Option<PathBuf>,
        #[arg(long, conflicts_with = "compare_trace")]
        from_frame: Option<u64>,
        #[arg(long, conflicts_with = "compare_trace")]
        to_frame: Option<u64>,
        #[arg(long, conflicts_with = "compare_trace")]
        min_calls: Option<usize>,
        #[arg(long)]
        top: Option<usize>,
        #[arg(long, conflicts_with = "compare_trace")]
        symbol_filter: Option<String>,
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
    /// Serve the MCP / JSON-RPC 2.0 inspection bridge over stdio.
    Serve {
        /// Multi-frame session bundle (`fn64.inspect.session-bundle.v1`) for steppable replay sessions.
        #[arg(long, conflicts_with = "rdram")]
        session: Option<PathBuf>,
        /// Static single-snapshot RDRAM binary (alternative to `--session`).
        #[arg(long, conflicts_with = "session")]
        rdram: Option<PathBuf>,
        #[arg(long, conflicts_with = "session")]
        title_id: Option<String>,
        #[arg(long = "dl", conflicts_with = "session")]
        dl_roots: Vec<String>,
        #[arg(long, conflicts_with = "session")]
        call_trace: Option<PathBuf>,
        #[arg(long, conflicts_with = "session")]
        projection_trace: Option<PathBuf>,
        #[arg(long, conflicts_with = "session")]
        symbols: Option<PathBuf>,
    },
}

fn load_candidates_file(
    path: &Path,
    expected_layout: RdramLayout,
    expected_type: ScanValueType,
) -> Result<Vec<u32>, InspectError> {
    let raw = std::fs::read_to_string(path)?;
    let value: serde_json::Value = serde_json::from_str(&raw)?;
    let schema = value.get("schema").and_then(serde_json::Value::as_str);

    let (prior_layout, prior_type, truncated, addrs_hex) = match schema {
        Some(CANDIDATE_SET_SCHEMA_V1) => {
            let file: CandidateSetFile = serde_json::from_value(value)?;
            (file.layout, file.value_type, file.truncated, file.addrs_hex)
        }
        Some(RDRAM_DIFF_SCHEMA_V1) => {
            let report: RdramDiffReport = serde_json::from_value(value)?;
            let addrs = report.matches.into_iter().map(|m| m.addr_hex).collect();
            (report.layout, report.value_type, report.truncated, addrs)
        }
        other => {
            return Err(InspectError::InvalidArgument(format!(
                "unsupported --candidates-in schema {:?} (expected `{CANDIDATE_SET_SCHEMA_V1}` or `{RDRAM_DIFF_SCHEMA_V1}`)",
                other
            )));
        }
    };

    if truncated {
        return Err(InspectError::InvalidArgument(format!(
            "cannot refine truncated candidate file `{}`; re-run the prior diff with --candidates-out or raise --limit",
            path.display()
        )));
    }
    if prior_layout != expected_layout {
        return Err(InspectError::InvalidArgument(format!(
            "--candidates-in layout {:?} does not match current --layout {:?}",
            prior_layout, expected_layout
        )));
    }
    if prior_type != expected_type {
        return Err(InspectError::InvalidArgument(format!(
            "--candidates-in value type {:?} does not match current --type {:?}",
            prior_type, expected_type
        )));
    }

    addrs_hex
        .iter()
        .map(|s| parse_u32_hex_or_dec(s))
        .collect::<Result<Vec<_>, _>>()
}

#[allow(clippy::too_many_arguments)]
fn build_predicate(
    kind: CliDiffPredicate,
    value: Option<f64>,
    delta: Option<f64>,
    min: Option<f64>,
    max: Option<f64>,
    tolerance: f64,
    mask: Option<&str>,
) -> Result<DiffPredicate, InspectError> {
    match kind {
        CliDiffPredicate::Changed => Ok(DiffPredicate::Changed),
        CliDiffPredicate::Unchanged => Ok(DiffPredicate::Unchanged),
        CliDiffPredicate::Increased => Ok(DiffPredicate::Increased),
        CliDiffPredicate::Decreased => Ok(DiffPredicate::Decreased),
        CliDiffPredicate::Delta => Ok(DiffPredicate::Delta {
            delta: delta.ok_or_else(|| {
                InspectError::InvalidArgument(
                    "--delta is required for --predicate delta".to_owned(),
                )
            })?,
            tolerance,
        }),
        CliDiffPredicate::Equals => Ok(DiffPredicate::Equals {
            value: value.ok_or_else(|| {
                InspectError::InvalidArgument(
                    "--value is required for --predicate equals".to_owned(),
                )
            })?,
            tolerance,
        }),
        CliDiffPredicate::InRange => Ok(DiffPredicate::InRange {
            min: min.ok_or_else(|| {
                InspectError::InvalidArgument(
                    "--min is required for --predicate in-range".to_owned(),
                )
            })?,
            max: max.ok_or_else(|| {
                InspectError::InvalidArgument(
                    "--max is required for --predicate in-range".to_owned(),
                )
            })?,
        }),
        CliDiffPredicate::BitmaskChanged => {
            let raw = mask.ok_or_else(|| {
                InspectError::InvalidArgument(
                    "--mask is required for --predicate bitmask-changed".to_owned(),
                )
            })?;
            Ok(DiffPredicate::BitmaskChanged {
                mask: parse_u32_hex_or_dec(raw)?,
            })
        }
    }
}

fn run(cli: Cli) -> Result<Option<String>, Box<dyn std::error::Error>> {
    let explicit_layout = cli.layout;
    let layout: RdramLayout = explicit_layout.map(Into::into).unwrap_or_default();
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
            Ok(Some(serde_json::to_string_pretty(&report)?))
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
            Ok(Some(serde_json::to_string_pretty(&report)?))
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
            Ok(Some(serde_json::to_string_pretty(&report)?))
        }
        Command::RdramDiff {
            before,
            after,
            range,
            value_type,
            predicate,
            value,
            delta,
            min,
            max,
            tolerance,
            mask,
            candidates_in,
            candidates_out,
            limit,
        } => {
            let before_bytes = std::fs::read(&before)?;
            let after_bytes = std::fs::read(&after)?;
            let scan_type: ScanValueType = value_type.into();
            let (start_addr, len) = match range.as_deref() {
                Some(spec_raw) => {
                    let spec = WatchSpec::parse(spec_raw)?;
                    (spec.addr, Some(spec.len))
                }
                None => (0x8000_0000, None),
            };
            let candidates = candidates_in
                .as_deref()
                .map(|path| load_candidates_file(path, layout, scan_type))
                .transpose()?;
            let pred = build_predicate(
                predicate,
                value,
                delta,
                min,
                max,
                tolerance,
                mask.as_deref(),
            )?;
            let query = RdramDiffQuery {
                before_snapshot_id: "before",
                after_snapshot_id: "after",
                start_addr,
                len,
                value_type: scan_type,
                predicate: pred,
                candidates: candidates.as_deref(),
                limit,
            };
            let outcome = diff_rdram_snapshots(&before_bytes, &after_bytes, layout, &query)?;
            if let Some(out_path) = candidates_out {
                let file = CandidateSetFile {
                    schema: CANDIDATE_SET_SCHEMA_V1.to_owned(),
                    layout,
                    value_type: scan_type,
                    total_matches: outcome.report.total_matches,
                    truncated: outcome.matched_addrs_truncated,
                    addrs_hex: outcome.matched_addrs.iter().copied().map(hex32).collect(),
                };
                std::fs::write(&out_path, serde_json::to_string_pretty(&file)?)?;
            }
            Ok(Some(serde_json::to_string_pretty(&outcome.report)?))
        }
        Command::CallCensus {
            trace,
            compare_trace,
            symbols,
            from_frame,
            to_frame,
            min_calls,
            top,
            symbol_filter,
        } => {
            let events: Vec<CallEventRecord> =
                serde_json::from_str(&std::fs::read_to_string(trace)?)?;
            let syms: Vec<SymbolEntry> = match symbols {
                Some(path) => serde_json::from_str(&std::fs::read_to_string(path)?)?,
                None => Vec::new(),
            };
            if let Some(after_path) = compare_trace {
                if top == Some(0) {
                    return Err(Box::new(InspectError::InvalidArgument(
                        "--top must be >= 1".to_owned(),
                    )));
                }
                let after_events: Vec<CallEventRecord> =
                    serde_json::from_str(&std::fs::read_to_string(after_path)?)?;
                let report = diff_call_census(&events, &after_events, &syms, top);
                Ok(Some(serde_json::to_string_pretty(&report)?))
            } else {
                let opts = CallCensusOptions {
                    from_frame,
                    to_frame,
                    min_calls: min_calls.unwrap_or(1),
                    top,
                    symbol_filter,
                };
                opts.validate()?;
                let report = compute_call_census(&events, &syms, &opts);
                Ok(Some(serde_json::to_string_pretty(&report)?))
            }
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
            Ok(Some(serde_json::to_string_pretty(&report)?))
        }
        Command::Serve {
            session,
            rdram,
            title_id,
            dl_roots,
            call_trace,
            projection_trace,
            symbols,
        } => {
            let backend: Box<dyn InspectSessionBackend> = if let Some(bundle_path) = session {
                if explicit_layout.is_some() {
                    return Err(Box::new(InspectError::InvalidArgument(
                        "--layout cannot be combined with --session (the session bundle declares its own layout)"
                            .to_owned(),
                    )));
                }
                Box::new(BundleSessionBackend::from_file(&bundle_path)?)
            } else if let Some(rdram_path) = rdram {
                let bytes = std::fs::read(&rdram_path)?;
                let roots: Vec<u32> = dl_roots
                    .iter()
                    .map(|raw| parse_u32_hex_or_dec(raw))
                    .collect::<Result<_, _>>()?;
                let calls: Vec<CallEventRecord> = match call_trace {
                    Some(path) => serde_json::from_str(&std::fs::read_to_string(path)?)?,
                    None => Vec::new(),
                };
                let projections: Vec<ProjectionCallRecord> = match projection_trace {
                    Some(path) => serde_json::from_str(&std::fs::read_to_string(path)?)?,
                    None => Vec::new(),
                };
                let syms: Vec<SymbolEntry> = match symbols {
                    Some(path) => serde_json::from_str(&std::fs::read_to_string(path)?)?,
                    None => Vec::new(),
                };
                Box::new(StaticSnapshotBackend::new(
                    title_id.unwrap_or_else(|| "untitled".to_owned()),
                    None,
                    layout,
                    bytes,
                    roots,
                    projections,
                    calls,
                    syms,
                )?)
            } else {
                return Err(Box::new(InspectError::InvalidArgument(
                    "serve requires either --session <bundle.json> or --rdram <snapshot.bin>"
                        .to_owned(),
                )));
            };
            let mut server = McpServer::new(InspectSession::new(backend));
            server.serve_stdio()?;
            Ok(None)
        }
    }
}

fn main() {
    let cli = Cli::parse();
    match run(cli) {
        Ok(Some(json)) => println!("{json}"),
        Ok(None) => {}
        Err(err) => {
            eprintln!("fn64-inspect error: {err}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_runtime::{RdramAddr, RdramViewMut};

    #[test]
    fn cli_subcommands_parse_and_emit_valid_json() {
        let dir = tempfile::tempdir().unwrap();
        let rdram_path = dir.path().join("rdram.bin");
        let mut rdram = vec![0u8; 0x4000];
        {
            let mut view = RdramViewMut::from_storage(&mut rdram);
            view.write_u32(RdramAddr::from_offset(0x100), 0xE900_0000);
            view.write_u32(RdramAddr::from_offset(0x108), 0xDF00_0000);
        }
        std::fs::write(&rdram_path, &rdram).unwrap();

        let cli = Cli::parse_from([
            "fn64-inspect",
            "dl-dump",
            "--rdram",
            rdram_path.to_str().unwrap(),
            "--start",
            "0x100",
        ]);
        let json = run(cli).expect("dl-dump json").expect("output");
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["schema"], "fn64.inspect.dl-dump.v1");
        assert_eq!(parsed["command_count"], 2);
        assert_eq!(parsed["commands"][0]["mnemonic"], "G_RDPFULLSYNC");
        assert_eq!(parsed["commands"][1]["mnemonic"], "G_ENDDL");

        // Verify `rdram-diff` CLI subcommand finds decreased u16 health value.
        let mut after = rdram.clone();
        {
            let mut b = RdramViewMut::from_storage(&mut rdram);
            b.write_u16(RdramAddr::from_offset(0x200), 100);
            let mut a = RdramViewMut::from_storage(&mut after);
            a.write_u16(RdramAddr::from_offset(0x200), 75);
        }
        std::fs::write(&rdram_path, &rdram).unwrap();
        let after_path = dir.path().join("after.bin");
        std::fs::write(&after_path, &after).unwrap();

        let diff_cli = Cli::parse_from([
            "fn64-inspect",
            "rdram-diff",
            "--before",
            rdram_path.to_str().unwrap(),
            "--after",
            after_path.to_str().unwrap(),
            "--type",
            "u16",
            "--predicate",
            "decreased",
        ]);
        let diff_json = run(diff_cli).expect("rdram-diff").expect("output");
        let diff_parsed: serde_json::Value = serde_json::from_str(&diff_json).unwrap();
        assert_eq!(diff_parsed["schema"], "fn64.inspect.rdram-diff.v1");
        assert_eq!(diff_parsed["total_matches"], 1);
        assert_eq!(diff_parsed["matches"][0]["addr_hex"], "0x80000200");
        assert_eq!(diff_parsed["matches"][0]["delta"], -25.0);

        // Verify chained `--candidates-in` narrowing and `call-census` + `--compare-trace`.
        let cand_path = dir.path().join("cand.json");
        std::fs::write(&cand_path, &diff_json).unwrap();
        let narrow_cli = Cli::parse_from([
            "fn64-inspect",
            "rdram-diff",
            "--before",
            rdram_path.to_str().unwrap(),
            "--after",
            after_path.to_str().unwrap(),
            "--type",
            "u16",
            "--predicate",
            "equals",
            "--value",
            "75",
            "--candidates-in",
            cand_path.to_str().unwrap(),
        ]);
        let narrow_json = run(narrow_cli).expect("narrow rdram-diff").expect("output");
        let narrow_parsed: serde_json::Value = serde_json::from_str(&narrow_json).unwrap();
        assert_eq!(narrow_parsed["total_matches"], 1);
        assert_eq!(narrow_parsed["matches"][0]["addr_hex"], "0x80000200");

        let trace_a = dir.path().join("trace_a.json");
        let trace_b = dir.path().join("trace_b.json");
        let syms_path = dir.path().join("syms.json");
        std::fs::write(
            &syms_path,
            r#"[{"vram":"0x80001000","size":"0x80","name":"tick_menu"},{"vram":"0x80002000","size":"0x80","name":"tick_match"}]"#,
        )
        .unwrap();
        std::fs::write(
            &trace_a,
            r#"[{"callee_vram":"0x80001000","caller_vram":"0x80001010","frame":1}]"#,
        )
        .unwrap();
        std::fs::write(
            &trace_b,
            r#"[{"callee_vram":"0x80002000","caller_vram":"0x80002010","frame":2}]"#,
        )
        .unwrap();

        let census_cli = Cli::parse_from([
            "fn64-inspect",
            "call-census",
            "--trace",
            trace_a.to_str().unwrap(),
            "--compare-trace",
            trace_b.to_str().unwrap(),
            "--symbols",
            syms_path.to_str().unwrap(),
        ]);
        let census_json = run(census_cli).expect("call-census diff").expect("output");
        let census_parsed: serde_json::Value = serde_json::from_str(&census_json).unwrap();
        assert_eq!(census_parsed["schema"], "fn64.inspect.call-census-diff.v1");
        assert_eq!(census_parsed["added_functions"][0]["symbol"], "tick_match");
        assert_eq!(census_parsed["removed_functions"][0]["symbol"], "tick_menu");
    }

    #[test]
    fn cli_candidates_out_preserves_matches_past_limit_and_rejects_truncated_or_mismatched_inputs()
    {
        let dir = tempfile::tempdir().unwrap();
        let before_path = dir.path().join("before.bin");
        let after_path = dir.path().join("after.bin");
        let report_path = dir.path().join("truncated_report.json");
        let cand_path = dir.path().join("full_candidates.json");

        // 300 changed big-endian u32 words (> default limit 256); target value 75 at index 299 (0x4ac).
        let before = vec![0u8; 0x1000];
        let mut after = vec![0u8; 0x1000];
        for i in 0..300u32 {
            let val = if i == 299 { 75 } else { i + 100 };
            let off = (i as usize) * 4;
            after[off..off + 4].copy_from_slice(&val.to_be_bytes());
        }
        std::fs::write(&before_path, &before).unwrap();
        std::fs::write(&after_path, &after).unwrap();

        let pass1 = Cli::parse_from([
            "fn64-inspect",
            "--layout",
            "big-endian",
            "rdram-diff",
            "--before",
            before_path.to_str().unwrap(),
            "--after",
            after_path.to_str().unwrap(),
            "--type",
            "u32",
            "--predicate",
            "changed",
            "--candidates-out",
            cand_path.to_str().unwrap(),
        ]);
        let report_json = run(pass1).expect("pass1").expect("output");
        let parsed: RdramDiffReport = serde_json::from_str(&report_json).unwrap();
        assert_eq!(parsed.total_matches, 300);
        assert_eq!(parsed.matches.len(), 256);
        assert!(parsed.truncated);
        std::fs::write(&report_path, &report_json).unwrap();

        // Refining the truncated report directly MUST fail loudly instead of silently dropping index 299.
        let bad_refine = Cli::parse_from([
            "fn64-inspect",
            "--layout",
            "big-endian",
            "rdram-diff",
            "--before",
            before_path.to_str().unwrap(),
            "--after",
            after_path.to_str().unwrap(),
            "--type",
            "u32",
            "--predicate",
            "equals",
            "--value",
            "75",
            "--candidates-in",
            report_path.to_str().unwrap(),
        ]);
        let err = run(bad_refine).unwrap_err();
        assert!(err.to_string().contains("truncated"));

        // Refining the lossless `--candidates-out` file recovers the target at 0x800004ac.
        let good_refine = Cli::parse_from([
            "fn64-inspect",
            "--layout",
            "big-endian",
            "rdram-diff",
            "--before",
            before_path.to_str().unwrap(),
            "--after",
            after_path.to_str().unwrap(),
            "--type",
            "u32",
            "--predicate",
            "equals",
            "--value",
            "75",
            "--candidates-in",
            cand_path.to_str().unwrap(),
        ]);
        let narrowed_json = run(good_refine).expect("good refine").expect("output");
        let narrowed: RdramDiffReport = serde_json::from_str(&narrowed_json).unwrap();
        assert_eq!(narrowed.total_matches, 1);
        assert_eq!(narrowed.matches[0].addr_hex, "0x800004ac");

        // Mismatched layout or value_type fails loudly.
        let wrong_layout = Cli::parse_from([
            "fn64-inspect",
            "--layout",
            "word-native",
            "rdram-diff",
            "--before",
            before_path.to_str().unwrap(),
            "--after",
            after_path.to_str().unwrap(),
            "--type",
            "u32",
            "--predicate",
            "changed",
            "--candidates-in",
            cand_path.to_str().unwrap(),
        ]);
        assert!(run(wrong_layout)
            .unwrap_err()
            .to_string()
            .contains("layout"));

        let wrong_type = Cli::parse_from([
            "fn64-inspect",
            "--layout",
            "big-endian",
            "rdram-diff",
            "--before",
            before_path.to_str().unwrap(),
            "--after",
            after_path.to_str().unwrap(),
            "--type",
            "u16",
            "--predicate",
            "changed",
            "--candidates-in",
            cand_path.to_str().unwrap(),
        ]);
        assert!(run(wrong_type)
            .unwrap_err()
            .to_string()
            .contains("value type"));
    }

    #[test]
    fn cli_rejects_conflicting_compare_trace_and_session_flags() {
        assert!(Cli::try_parse_from([
            "fn64-inspect",
            "call-census",
            "--trace",
            "a.json",
            "--compare-trace",
            "b.json",
            "--min-calls",
            "2",
        ])
        .is_err());

        assert!(Cli::try_parse_from([
            "fn64-inspect",
            "serve",
            "--session",
            "s.json",
            "--symbols",
            "syms.json",
        ])
        .is_err());
    }
}
