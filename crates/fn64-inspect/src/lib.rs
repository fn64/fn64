//! Agent-accessible headless N64 display-list, TMEM, interactive RDRAM
//! watch/diff, symbol/function call census, projection/HUD hook scanner, and
//! MCP/JSON-RPC server bridge (`fn64-inspect`).
//!
//! All inspection routines operate on explicit caller-supplied RDRAM / stream /
//! call-trace inputs or read-only [`InspectSessionBackend`] hooks and produce
//! deterministic, versioned JSON schemas with zero ROM bytes or title-specific
//! hardcoded addresses.

pub mod census;
pub mod diff;
pub mod mcp;
pub mod profile;
pub mod session;

pub use census::{
    compute_call_census, diff_call_census, CallCensusDiffReport, CallCensusOptions,
    CallCensusReport, CallEventRecord, CallerCountEntry, FunctionCensusDelta, FunctionCensusEntry,
    SymbolEntry, SymbolResolver, CALL_CENSUS_DIFF_SCHEMA_V1, CALL_CENSUS_SCHEMA_V1,
};
pub use diff::{
    diff_named_watches, diff_rdram_snapshots, read_rdram_region, read_scan_value,
    validate_rdram_layout_len, CandidateSetFile, DecodedScanValue, DiffPredicate, NamedWatch,
    RdramDiffEntry, RdramDiffOutcome, RdramDiffQuery, RdramDiffReport, RdramReadReport,
    ScanValueType, WatchRole, WatchSnapshotDiffEntry, WatchSnapshotDiffReport,
    CANDIDATE_SET_SCHEMA_V1, DEFAULT_DIFF_LIMIT, MAX_CANDIDATE_SET_LEN, MAX_DIFF_LIMIT,
    MAX_WATCH_SCAN_BYTES, RDRAM_DIFF_SCHEMA_V1, WATCH_SNAPSHOT_DIFF_SCHEMA_V1,
};
pub use mcp::{
    JsonRpcError, JsonRpcResponse, McpServer, JSONRPC_DOMAIN_ERROR, JSONRPC_INVALID_PARAMS,
    JSONRPC_INVALID_REQUEST, JSONRPC_METHOD_NOT_FOUND, JSONRPC_PARSE_ERROR, JSONRPC_REPLY_BUDGET,
    JSONRPC_RESOURCE_NOT_FOUND, MAX_RPC_BATCH_ITEMS, MAX_RPC_MESSAGE_BYTES, MAX_RPC_REPLY_BYTES,
    MCP_PROTOCOL_VERSION_2024, MCP_PROTOCOL_VERSION_2025,
};
pub use profile::{
    draft_title_profile, HudAnchorDraft, RecommendedHookDecl, RecommendedSettingDecl,
    TitleProfileDraft, WatchedAddressDraft, TITLE_PROFILE_DRAFT_SCHEMA_V1,
};
pub use session::{
    BundleSessionBackend, CandidateSetSummary, InspectPadInput, InspectSession,
    InspectSessionBackend, LiveGuestState, LiveSessionBackend, SessionBundleFrame,
    SessionBundleManifest, SessionStatus, SnapshotSummary, StaticSnapshotBackend,
    DEFAULT_MAX_CANDIDATE_SETS, DEFAULT_MAX_SNAPSHOTS, DEFAULT_MAX_WATCHES, LIVE_SNAPSHOT_ID,
    MAX_STEP_FRAMES, SESSION_BUNDLE_SCHEMA_V1,
};

use fn64_runtime::rdram::DEFAULT_RDRAM_SIZE;
use fn64_runtime::{RdramAddr, RdramView};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

pub const DL_DUMP_SCHEMA_V1: &str = "fn64.inspect.dl-dump.v1";
pub const TMEM_DUMP_SCHEMA_V1: &str = "fn64.inspect.tmem-dump.v1";
pub const RDRAM_WATCH_SCHEMA_V1: &str = "fn64.inspect.rdram-watch.v1";
pub const SCAN_HOOKS_SCHEMA_V1: &str = "fn64.inspect.scan-hooks.v1";

const MAX_DL_DEPTH: usize = 32;
const MAX_DL_COMMANDS: usize = 16_384;
const MAX_HOOK_REPORT_ENTRIES: usize = 4_096;
pub(crate) const FOUR_THREE_BITS: u32 = (4.0f32 / 3.0).to_bits();

// Public F3DEX2 GBI opcodes (`ultra64/gbi.h`).
const G_VTX: u8 = 0x01;
const G_TRI1: u8 = 0x05;
const G_TRI2: u8 = 0x06;
const G_QUAD: u8 = 0x07;
const G_POPMTX: u8 = 0xD8;
const G_MOVEWORD: u8 = 0xDB;
const G_MTX: u8 = 0xDC;
const G_DL: u8 = 0xDE;
const G_ENDDL: u8 = 0xDF;
const G_RDPHALF_1: u8 = 0xE1;
const G_TEXRECT: u8 = 0xE4;
const G_TEXRECTFLIP: u8 = 0xE5;
const G_RDPLOADSYNC: u8 = 0xE6;
const G_RDPPIPESYNC: u8 = 0xE7;
const G_RDPTILESYNC: u8 = 0xE8;
const G_RDPFULLSYNC: u8 = 0xE9;
const G_SETKEYGB: u8 = 0xEA;
const G_SETKEYR: u8 = 0xEB;
const G_SETCONVERT: u8 = 0xEC;
const G_SETSCISSOR: u8 = 0xED;
const G_SETPRIMDEPTH: u8 = 0xEE;
const G_SETOTHERMODE_L: u8 = 0xE2;
const G_SETOTHERMODE_H: u8 = 0xE3;
const G_RDPSETOTHERMODE: u8 = 0xEF;
const G_LOADTLUT: u8 = 0xF0;
const G_RDPHALF_2: u8 = 0xF1;
const G_SETTILESIZE: u8 = 0xF2;
const G_LOADBLOCK: u8 = 0xF3;
const G_LOADTILE: u8 = 0xF4;
const G_SETTILE: u8 = 0xF5;
const G_FILLRECT: u8 = 0xF6;
const G_SETFILLCOLOR: u8 = 0xF7;
const G_SETFOGCOLOR: u8 = 0xF8;
const G_SETBLENDCOLOR: u8 = 0xF9;
const G_SETPRIMCOLOR: u8 = 0xFA;
const G_SETENVCOLOR: u8 = 0xFB;
const G_SETCOMBINE: u8 = 0xFC;
const G_SETTIMG: u8 = 0xFD;
const G_SETZIMG: u8 = 0xFE;
const G_SETCIMG: u8 = 0xFF;

// `G_MOVEWORD` segment table index (`G_MW_SEGMENT`).
const G_MW_SEGMENT: u8 = 0x06;
// `G_MTX` projection flag (`G_MTX_PROJECTION` in F3DEX2).
const G_MTX_PROJECTION: u8 = 0x04;

/// Byte layout of an RDRAM snapshot file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RdramLayout {
    /// N64Recomp host-native 32-bit word layout (logical byte `n` at `n ^ 3`).
    #[default]
    WordNative,
    /// Flat big-endian logical N64 byte order.
    BigEndian,
}

/// Display-list decoding mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DlMode {
    #[default]
    F3dex2,
    RawRdp,
}

#[derive(Debug, thiserror::Error)]
pub enum InspectError {
    #[error("address {addr:#010x} (length {len}) is out of bounds for RDRAM of {rdram_len} bytes")]
    OutOfBounds {
        addr: u32,
        len: usize,
        rdram_len: usize,
    },
    #[error("unaligned address {addr:#010x} (expected multiple of {align})")]
    Unaligned { addr: u32, align: u32 },
    #[error("WordNative RDRAM snapshot length {rdram_len} is not a multiple of 4 bytes")]
    UnalignedRdramLength { rdram_len: usize },
    #[error("display-list recursion depth exceeded {MAX_DL_DEPTH} at {addr:#010x}")]
    DepthExceeded { addr: u32 },
    #[error("G_DL at {addr:#010x} has unresolved target {target:#010x}")]
    UnresolvedDlTarget { addr: u32, target: u32 },
    #[error("total display-list command budget exceeded {MAX_DL_COMMANDS} at {addr:#010x}")]
    CommandBudgetExceeded { addr: u32 },
    #[error("hook report entry budget exceeded {MAX_HOOK_REPORT_ENTRIES}")]
    HookReportBudgetExceeded,
    #[error("invalid watch specification `{0}` (expected <ADDR>:<LEN>[:<LABEL>])")]
    InvalidWatchSpec(String),
    #[error("invalid hex integer `{0}`")]
    InvalidHex(String),
    #[error("invalid snapshot id `{0}` (must be non-empty and not reserved `live`)")]
    InvalidSnapshotId(String),
    #[error("snapshot `{0}` already exists (pass overwrite=true to replace)")]
    DuplicateSnapshotId(String),
    #[error("unknown snapshot `{0}`")]
    UnknownSnapshot(String),
    #[error("snapshot limit exceeded (maximum {limit} snapshots; drop one before capturing more)")]
    SnapshotLimitExceeded { limit: usize },
    #[error("candidate set limit exceeded (maximum {limit} candidate sets; drop one first)")]
    CandidateSetLimitExceeded { limit: usize },
    #[error("watch limit exceeded (maximum {limit} watches; remove one first)")]
    WatchLimitExceeded { limit: usize },
    #[error("unknown candidate set `{0}`")]
    UnknownCandidateSet(String),
    #[error(
        "candidate set `{id}` was truncated at {count} addresses (cap {max_len}) and cannot be refined without losing matches"
    )]
    TruncatedCandidateSet {
        id: String,
        count: usize,
        max_len: usize,
    },
    #[error(
        "candidate set `{id}` has value type {expected:?} and cannot be refined as {actual:?}"
    )]
    CandidateSetTypeMismatch {
        id: String,
        expected: ScanValueType,
        actual: ScanValueType,
    },
    #[error(
        "backend {trace_kind} trace shrank below snapshot `{snapshot_id}` watermark ({recorded_index} > current len {current_len})"
    )]
    TraceTruncated {
        snapshot_id: String,
        trace_kind: &'static str,
        recorded_index: usize,
        current_len: usize,
    },
    #[error("guest step failed on frame {frame} after advancing {completed} frame(s): {message}")]
    StepFailed {
        frame: u64,
        completed: u32,
        message: String,
    },
    #[error("watch `{0}` already exists (pass overwrite=true to replace)")]
    DuplicateWatch(String),
    #[error("unknown watch `{0}`")]
    UnknownWatch(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("session does not support stepping or input injection: {0}")]
    SessionNotSteppable(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

pub fn hex32(v: u32) -> String {
    format!("0x{v:08x}")
}

pub fn hex8(v: u8) -> String {
    format!("0x{v:02x}")
}

pub fn parse_u32_hex_or_dec(raw: &str) -> Result<u32, InspectError> {
    let trimmed = raw.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u32::from_str_radix(hex, 16).map_err(|_| InspectError::InvalidHex(raw.to_owned()))
    } else {
        trimmed
            .parse::<u32>()
            .map_err(|_| InspectError::InvalidHex(raw.to_owned()))
    }
}

pub fn physical_offset(addr: u32) -> Option<usize> {
    rdram_alias_offset(addr).filter(|&offset| offset < DEFAULT_RDRAM_SIZE)
}

fn rdram_alias_offset(addr: u32) -> Option<usize> {
    match addr >> 24 {
        0x00 | 0x80 | 0xA0 => Some((addr & 0x00ff_ffff) as usize),
        _ => None,
    }
}

fn read_u32_layout(rdram: &[u8], offset: usize, layout: RdramLayout) -> Result<u32, InspectError> {
    validate_rdram_layout_len(rdram, layout)?;
    if offset.checked_add(4).is_none_or(|end| end > rdram.len()) {
        return Err(InspectError::OutOfBounds {
            addr: offset as u32,
            len: 4,
            rdram_len: rdram.len(),
        });
    }
    Ok(match layout {
        RdramLayout::WordNative => {
            if !offset.is_multiple_of(4) {
                return Err(InspectError::Unaligned {
                    addr: offset as u32,
                    align: 4,
                });
            }
            RdramView::from_storage(rdram).read_u32(RdramAddr::from_offset(offset as u32))
        }
        RdramLayout::BigEndian => u32::from_be_bytes(rdram[offset..offset + 4].try_into().unwrap()),
    })
}

pub(crate) fn read_logical_bytes(
    rdram: &[u8],
    offset: usize,
    len: usize,
    layout: RdramLayout,
) -> Result<Vec<u8>, InspectError> {
    validate_rdram_layout_len(rdram, layout)?;
    if offset.checked_add(len).is_none_or(|end| end > rdram.len()) {
        return Err(InspectError::OutOfBounds {
            addr: offset as u32,
            len,
            rdram_len: rdram.len(),
        });
    }
    match layout {
        RdramLayout::WordNative => Ok(RdramView::from_storage(rdram)
            .read_logical_bytes(RdramAddr::from_offset(offset as u32), len as u32)),
        RdramLayout::BigEndian => Ok(rdram[offset..offset + len].to_vec()),
    }
}

pub(crate) fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

fn resolve_segmented(segments: &[Option<u32>; 16], addr: u32) -> Option<usize> {
    if rdram_alias_offset(addr).is_some() {
        return physical_offset(addr);
    }
    let base = (*segments.get((addr >> 24) as usize)?)?;
    let combined = base.checked_add(addr & 0x00FF_FFFF)?;
    physical_offset(combined)
}

fn opcode_mnemonic(op: u8, mode: DlMode) -> &'static str {
    let canonical = match mode {
        DlMode::F3dex2 => op,
        DlMode::RawRdp => op | 0xC0,
    };
    match canonical {
        G_VTX => "G_VTX",
        G_TRI1 => "G_TRI1",
        G_TRI2 => "G_TRI2",
        G_QUAD => "G_QUAD",
        G_POPMTX => "G_POPMTX",
        G_MOVEWORD => "G_MOVEWORD",
        G_MTX => "G_MTX",
        G_DL => "G_DL",
        G_ENDDL => "G_ENDDL",
        G_RDPHALF_1 => "G_RDPHALF_1",
        G_SETOTHERMODE_L => "G_SETOTHERMODE_L",
        G_SETOTHERMODE_H => "G_SETOTHERMODE_H",
        G_TEXRECT => "G_TEXRECT",
        G_TEXRECTFLIP => "G_TEXRECTFLIP",
        G_RDPLOADSYNC => "G_RDPLOADSYNC",
        G_RDPPIPESYNC => "G_RDPPIPESYNC",
        G_RDPTILESYNC => "G_RDPTILESYNC",
        G_RDPFULLSYNC => "G_RDPFULLSYNC",
        G_SETKEYGB => "G_SETKEYGB",
        G_SETKEYR => "G_SETKEYR",
        G_SETCONVERT => "G_SETCONVERT",
        G_SETSCISSOR => "G_SETSCISSOR",
        G_SETPRIMDEPTH => "G_SETPRIMDEPTH",
        G_RDPSETOTHERMODE => "G_RDPSETOTHERMODE",
        G_LOADTLUT => "G_LOADTLUT",
        G_RDPHALF_2 => "G_RDPHALF_2",
        G_SETTILESIZE => "G_SETTILESIZE",
        G_LOADBLOCK => "G_LOADBLOCK",
        G_LOADTILE => "G_LOADTILE",
        G_SETTILE => "G_SETTILE",
        G_FILLRECT => "G_FILLRECT",
        G_SETFILLCOLOR => "G_SETFILLCOLOR",
        G_SETFOGCOLOR => "G_SETFOGCOLOR",
        G_SETBLENDCOLOR => "G_SETBLENDCOLOR",
        G_SETPRIMCOLOR => "G_SETPRIMCOLOR",
        G_SETENVCOLOR => "G_SETENVCOLOR",
        G_SETCOMBINE => "G_SETCOMBINE",
        G_SETTIMG => "G_SETTIMG",
        G_SETZIMG => "G_SETZIMG",
        G_SETCIMG => "G_SETCIMG",
        _ => "UNKNOWN",
    }
}

fn image_format_name(fmt: u8) -> &'static str {
    match fmt {
        0 => "RGBA",
        1 => "YUV",
        2 => "CI",
        3 => "IA",
        4 => "I",
        _ => "UNKNOWN",
    }
}

fn image_size_bits(siz: u8) -> u32 {
    match siz {
        0 => 4,
        1 => 8,
        2 => 16,
        3 => 32,
        _ => 0,
    }
}

// ============================================================================
// 1. `dl-dump`
// ============================================================================

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DlCommandEntry {
    pub index: usize,
    pub addr_hex: String,
    pub depth: usize,
    pub opcode_hex: String,
    pub mnemonic: String,
    pub w0_hex: String,
    pub w1_hex: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_addr_hex: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DlDumpReport {
    pub schema: String,
    pub mode: DlMode,
    pub layout: RdramLayout,
    pub start_addr_hex: String,
    pub end_addr_hex: Option<String>,
    pub command_count: usize,
    pub opcode_histogram: BTreeMap<String, usize>,
    pub commands: Vec<DlCommandEntry>,
}

pub fn dump_display_list(
    rdram: &[u8],
    start_addr: u32,
    end_addr: Option<u32>,
    mode: DlMode,
    layout: RdramLayout,
) -> Result<DlDumpReport, InspectError> {
    let mut remaining_commands = MAX_DL_COMMANDS;
    dump_dl_with_budget(
        rdram,
        start_addr,
        end_addr,
        mode,
        layout,
        &mut remaining_commands,
    )
}

fn dump_dl_with_budget(
    rdram: &[u8],
    start_addr: u32,
    end_addr: Option<u32>,
    mode: DlMode,
    layout: RdramLayout,
    remaining_commands: &mut usize,
) -> Result<DlDumpReport, InspectError> {
    validate_rdram_layout_len(rdram, layout)?;
    let start_phys = physical_offset(start_addr).ok_or(InspectError::OutOfBounds {
        addr: start_addr,
        len: 8,
        rdram_len: rdram.len(),
    })?;
    if !start_phys.is_multiple_of(8) {
        return Err(InspectError::Unaligned {
            addr: start_addr,
            align: 8,
        });
    }
    let end_phys = match end_addr {
        Some(end) => {
            let p = rdram_alias_offset(end)
                .filter(|&p| p <= rdram.len())
                .ok_or(InspectError::OutOfBounds {
                    addr: end,
                    len: 0,
                    rdram_len: rdram.len(),
                })?;
            if !p.is_multiple_of(8) {
                return Err(InspectError::Unaligned {
                    addr: end,
                    align: 8,
                });
            }
            Some(p)
        }
        None => None,
    };

    let mut segments = [None; 16];
    let mut commands = Vec::new();
    let mut histogram: BTreeMap<String, usize> = BTreeMap::new();

    walk_dl(
        rdram,
        start_phys,
        end_phys,
        mode,
        layout,
        0,
        &mut segments,
        &mut commands,
        &mut histogram,
        remaining_commands,
    )?;

    Ok(DlDumpReport {
        schema: DL_DUMP_SCHEMA_V1.to_owned(),
        mode,
        layout,
        start_addr_hex: hex32(start_addr),
        end_addr_hex: end_addr.map(hex32),
        command_count: commands.len(),
        opcode_histogram: histogram,
        commands,
    })
}

#[allow(clippy::too_many_arguments)]
fn walk_dl(
    rdram: &[u8],
    start_phys: usize,
    end_phys: Option<usize>,
    mode: DlMode,
    layout: RdramLayout,
    depth: usize,
    segments: &mut [Option<u32>; 16],
    out: &mut Vec<DlCommandEntry>,
    histogram: &mut BTreeMap<String, usize>,
    remaining_commands: &mut usize,
) -> Result<(), InspectError> {
    if depth > MAX_DL_DEPTH {
        return Err(InspectError::DepthExceeded {
            addr: start_phys as u32,
        });
    }
    let mut pc = start_phys;
    loop {
        if let Some(end) = end_phys {
            if pc >= end {
                break;
            }
        }
        *remaining_commands = remaining_commands
            .checked_sub(1)
            .ok_or(InspectError::CommandBudgetExceeded { addr: pc as u32 })?;
        let w0 = read_u32_layout(rdram, pc, layout)?;
        let w1 = read_u32_layout(rdram, pc + 4, layout)?;
        let raw_op = (w0 >> 24) as u8;
        let canonical_op = match mode {
            DlMode::F3dex2 => raw_op,
            DlMode::RawRdp => raw_op | 0xC0,
        };
        let mnemonic = opcode_mnemonic(raw_op, mode);
        *histogram.entry(mnemonic.to_owned()).or_insert(0) += 1;

        let mut target_addr_hex = None;
        let mut child_dl = None;
        let mut detail = None;

        if mode == DlMode::F3dex2 {
            match canonical_op {
                G_MOVEWORD => {
                    let index = ((w0 >> 16) & 0xFF) as u8;
                    let offset = (w0 & 0xFFFF) as u16;
                    if index == G_MW_SEGMENT {
                        let seg = ((offset / 4) & 0x0F) as usize;
                        let base = physical_offset(w1).ok_or(InspectError::OutOfBounds {
                            addr: w1,
                            len: 1,
                            rdram_len: rdram.len(),
                        })? as u32;
                        segments[seg] = Some(base);
                        detail = Some(format!("segment[{seg}] = {}", hex32(base)));
                    }
                }
                G_MTX => {
                    let params = (w0 & 0xFF) as u8;
                    let resolved = resolve_segmented(segments, w1);
                    target_addr_hex = resolved.map(|p| hex32(p as u32));
                    let proj = (params & G_MTX_PROJECTION) != 0;
                    detail = Some(format!("params={:#04x} projection={proj}", params));
                }
                G_DL => {
                    let branch_no_push = ((w0 >> 16) & 0xFF) != 0;
                    // The reference renderer starts with zero segment bases. A snapshot
                    // walk only knows the segment bases established by its command stream.
                    let child = resolve_segmented(segments, w1).ok_or(
                        InspectError::UnresolvedDlTarget {
                            addr: pc as u32,
                            target: w1,
                        },
                    )?;
                    child_dl = Some((child, branch_no_push));
                    target_addr_hex = Some(hex32(child as u32));
                    detail = Some(if branch_no_push {
                        "branch (no return)".to_owned()
                    } else {
                        "call (push)".to_owned()
                    });
                }
                G_SETTIMG | G_SETCIMG | G_SETZIMG => {
                    let fmt = image_format_name(((w0 >> 21) & 0x7) as u8);
                    let siz = image_size_bits(((w0 >> 19) & 0x3) as u8);
                    let width = (w0 & 0x0FFF) + 1;
                    let resolved = resolve_segmented(segments, w1);
                    target_addr_hex = resolved.map(|p| hex32(p as u32));
                    detail = Some(format!("fmt={fmt} siz={siz}b width={width}"));
                }
                G_TEXRECT | G_TEXRECTFLIP => {
                    let lrx = ((w0 >> 12) & 0x0FFF) as f32 / 4.0;
                    let lry = (w0 & 0x0FFF) as f32 / 4.0;
                    let tile = (w1 >> 24) & 0x7;
                    let ulx = ((w1 >> 12) & 0x0FFF) as f32 / 4.0;
                    let uly = (w1 & 0x0FFF) as f32 / 4.0;
                    detail = Some(format!(
                        "tile={tile} rect=({ulx:.2},{uly:.2})..({lrx:.2},{lry:.2})"
                    ));
                }
                _ => {}
            }
        }

        out.push(DlCommandEntry {
            index: out.len(),
            addr_hex: hex32(pc as u32),
            depth,
            opcode_hex: hex8(raw_op),
            mnemonic: mnemonic.to_owned(),
            w0_hex: hex32(w0),
            w1_hex: hex32(w1),
            target_addr_hex,
            detail,
        });

        pc += 8;

        if mode == DlMode::F3dex2 && canonical_op == G_ENDDL {
            break;
        }
        if let Some((child_phys, branch_no_push)) = child_dl {
            walk_dl(
                rdram,
                child_phys,
                None,
                mode,
                layout,
                depth + 1,
                segments,
                out,
                histogram,
                remaining_commands,
            )?;
            if branch_no_push {
                break;
            }
        }
    }
    Ok(())
}

// ============================================================================
// 2. `tmem-dump`
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TmemTextureEntry {
    pub load_index: usize,
    pub dl_addr_hex: String,
    pub load_op: String,
    pub dram_addr_hex: String,
    pub format: String,
    pub size_bits: u32,
    pub tile: u8,
    pub tmem_addr_words: u16,
    pub line_words: u16,
    pub width: u32,
    pub height: u32,
    pub byte_len: usize,
    pub sha256_hex: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TmemDumpReport {
    pub schema: String,
    pub mode: DlMode,
    pub layout: RdramLayout,
    pub start_addr_hex: String,
    pub texture_count: usize,
    pub textures: Vec<TmemTextureEntry>,
}

#[derive(Debug, Clone, Copy)]
struct ActiveTimg {
    fmt: u8,
    siz: u8,
    width: u32,
    address: TimgAddress,
}

#[derive(Debug, Clone, Copy)]
enum TimgAddress {
    Physical(usize),
    Unresolved(u32),
}

impl TimgAddress {
    fn physical(self, rdram_len: usize) -> Result<usize, InspectError> {
        match self {
            Self::Physical(addr) => Ok(addr),
            Self::Unresolved(addr) => Err(InspectError::OutOfBounds {
                addr,
                len: 1,
                rdram_len,
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct TileDesc {
    fmt: u8,
    siz: u8,
    line_words: u16,
    tmem_words: u16,
}

pub fn dump_tmem_textures(
    rdram: &[u8],
    start_addr: u32,
    end_addr: Option<u32>,
    mode: DlMode,
    layout: RdramLayout,
) -> Result<TmemDumpReport, InspectError> {
    let dl = dump_display_list(rdram, start_addr, end_addr, mode, layout)?;
    let mut timg: Option<ActiveTimg> = None;
    let mut tiles = [TileDesc::default(); 8];
    let mut textures = Vec::new();

    for cmd in &dl.commands {
        let w0 = parse_u32_hex_or_dec(&cmd.w0_hex)?;
        let w1 = parse_u32_hex_or_dec(&cmd.w1_hex)?;
        let raw_op = (w0 >> 24) as u8;
        let op = match mode {
            DlMode::F3dex2 => raw_op,
            DlMode::RawRdp => raw_op | 0xC0,
        };
        match op {
            G_SETTIMG => {
                let siz = ((w0 >> 19) & 0x3) as u8;
                let resolved = match mode {
                    DlMode::F3dex2 => cmd
                        .target_addr_hex
                        .as_deref()
                        .map(parse_u32_hex_or_dec)
                        .transpose()?
                        .map(|addr| addr as usize),
                    DlMode::RawRdp => physical_offset(w1),
                };
                let address = match resolved {
                    Some(addr) if addr < rdram.len() => TimgAddress::Physical(addr),
                    _ => TimgAddress::Unresolved(w1),
                };
                timg = Some(ActiveTimg {
                    fmt: ((w0 >> 21) & 0x7) as u8,
                    siz,
                    width: (w0 & 0x0fff) + 1,
                    address,
                });
            }
            G_SETTILE => {
                let fmt = ((w0 >> 21) & 0x7) as u8;
                let siz = ((w0 >> 19) & 0x3) as u8;
                let line_words = ((w0 >> 9) & 0x01FF) as u16;
                let tmem_words = (w0 & 0x01FF) as u16;
                let tile = ((w1 >> 24) & 0x7) as usize;
                tiles[tile] = TileDesc {
                    fmt,
                    siz,
                    line_words,
                    tmem_words,
                };
            }
            G_LOADTILE | G_LOADBLOCK | G_LOADTLUT => {
                let src = timg.ok_or_else(|| {
                    InspectError::InvalidArgument(format!(
                        "{} at {} has no G_SETTIMG texture source",
                        cmd.mnemonic, cmd.addr_hex
                    ))
                })?;
                let dram_phys = src.address.physical(rdram.len())?;
                let tile_idx = ((w1 >> 24) & 0x7) as usize;
                let tile = tiles[tile_idx];
                let (fmt, siz) = match op {
                    G_LOADTILE => (src.fmt, src.siz),
                    G_LOADBLOCK => (tile.fmt, src.siz),
                    G_LOADTLUT => (tile.fmt, tile.siz.max(src.siz)),
                    _ => unreachable!(),
                };
                let size_bits = image_size_bits(siz);
                let (first_texel, width, height, transfer_bits) = match op {
                    G_LOADBLOCK => {
                        let s = (w0 >> 12) & 0x0fff;
                        let t = w0 & 0x0fff;
                        let high_s = (w1 >> 12) & 0x0fff;
                        if high_s < s {
                            return Err(InspectError::InvalidArgument(format!(
                                "G_LOADBLOCK at {} has inverted source span {s}..={high_s}",
                                cmd.addr_hex
                            )));
                        }
                        (t * src.width + s, high_s - s + 1, 1, size_bits)
                    }
                    G_LOADTLUT => {
                        let first = (w0 >> 14) & 0x03ff;
                        let last = (w1 >> 14) & 0x03ff;
                        let count = last.checked_sub(first).ok_or_else(|| {
                            InspectError::InvalidArgument(format!(
                                "G_LOADTLUT at {} has inverted source span {first}..={last}",
                                cmd.addr_hex
                            ))
                        })? + 1;
                        if count > 256 {
                            return Err(InspectError::InvalidArgument(format!(
                                "G_LOADTLUT at {} requested {count} entries, exceeding the 256-entry TLUT",
                                cmd.addr_hex
                            )));
                        }
                        (((w0 >> 2) & 0x03ff) * src.width + first, count, 1, 16)
                    }
                    G_LOADTILE => {
                        let x = ((w0 >> 12) & 0x0fff) >> 2;
                        let y = (w0 & 0x0fff) >> 2;
                        let high_x = ((w1 >> 12) & 0x0fff) >> 2;
                        let high_y = (w1 & 0x0fff) >> 2;
                        if high_x < x || high_y < y {
                            return Err(InspectError::InvalidArgument(format!(
                                "G_LOADTILE at {} has inverted source bounds ({x}, {y})..=({high_x}, {high_y})",
                                cmd.addr_hex
                            )));
                        }
                        (y * src.width + x, high_x - x + 1, high_y - y + 1, size_bits)
                    }
                    _ => unreachable!(),
                };
                let mut digest = Sha256::new();
                let mut byte_len = 0;
                for row in 0..height {
                    let first_bit = (first_texel + row * src.width) * transfer_bits;
                    let start = (first_bit / 8) as usize;
                    let end = (first_bit + width * transfer_bits).div_ceil(8) as usize;
                    let bytes = read_logical_bytes(rdram, dram_phys + start, end - start, layout)?;
                    byte_len += bytes.len();
                    digest.update(bytes);
                }
                textures.push(TmemTextureEntry {
                    load_index: textures.len(),
                    dl_addr_hex: cmd.addr_hex.clone(),
                    load_op: cmd.mnemonic.clone(),
                    dram_addr_hex: hex32(dram_phys as u32),
                    format: image_format_name(fmt).to_owned(),
                    size_bits,
                    tile: tile_idx as u8,
                    tmem_addr_words: tile.tmem_words,
                    line_words: tile.line_words,
                    width,
                    height,
                    byte_len,
                    sha256_hex: encode_hex(&digest.finalize()),
                });
            }
            _ => {}
        }
    }

    Ok(TmemDumpReport {
        schema: TMEM_DUMP_SCHEMA_V1.to_owned(),
        mode,
        layout,
        start_addr_hex: hex32(start_addr),
        texture_count: textures.len(),
        textures,
    })
}

// ============================================================================
// 3. `rdram-watch`
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchSpec {
    pub addr: u32,
    pub len: usize,
    pub label: Option<String>,
}

impl WatchSpec {
    pub fn parse(raw: &str) -> Result<Self, InspectError> {
        let parts: Vec<&str> = raw.split(':').collect();
        if parts.len() < 2 || parts.len() > 3 {
            return Err(InspectError::InvalidWatchSpec(raw.to_owned()));
        }
        let addr = parse_u32_hex_or_dec(parts[0])?;
        let len = parse_u32_hex_or_dec(parts[1])? as usize;
        if len == 0 {
            return Err(InspectError::InvalidWatchSpec(raw.to_owned()));
        }
        let label = parts
            .get(2)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        Ok(Self { addr, len, label })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WordDiffEntry {
    pub offset_hex: String,
    pub before_u32_hex: String,
    pub after_u32_hex: String,
    pub before_f32: Option<f32>,
    pub after_f32: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WatchRangeReport {
    pub label: Option<String>,
    pub addr_hex: String,
    pub len: usize,
    pub before_sha256_hex: String,
    pub after_sha256_hex: Option<String>,
    pub changed_bytes: usize,
    pub before_hex: String,
    pub after_hex: Option<String>,
    pub word_diffs: Vec<WordDiffEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RdramWatchReport {
    pub schema: String,
    pub layout: RdramLayout,
    pub watches: Vec<WatchRangeReport>,
}

pub fn inspect_rdram_watches(
    before_rdram: &[u8],
    after_rdram: Option<&[u8]>,
    specs: &[WatchSpec],
    layout: RdramLayout,
) -> Result<RdramWatchReport, InspectError> {
    validate_rdram_layout_len(before_rdram, layout)?;
    if let Some(after) = after_rdram {
        validate_rdram_layout_len(after, layout)?;
    }
    let mut watches = Vec::with_capacity(specs.len());
    for spec in specs {
        let phys = physical_offset(spec.addr).ok_or(InspectError::OutOfBounds {
            addr: spec.addr,
            len: spec.len,
            rdram_len: before_rdram.len(),
        })?;
        let before_bytes = read_logical_bytes(before_rdram, phys, spec.len, layout)?;
        let before_sha256_hex = encode_hex(&Sha256::digest(&before_bytes));

        let (after_sha256_hex, after_hex, changed_bytes, word_diffs) =
            if let Some(after) = after_rdram {
                let after_bytes = read_logical_bytes(after, phys, spec.len, layout)?;
                let sha = encode_hex(&Sha256::digest(&after_bytes));
                let changed = before_bytes
                    .iter()
                    .zip(after_bytes.iter())
                    .filter(|(a, b)| a != b)
                    .count();
                let mut diffs = Vec::new();
                for (word_idx, (bw, aw)) in before_bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(after_bytes.as_chunks::<4>().0.iter())
                    .enumerate()
                {
                    let b_u32 = u32::from_be_bytes(*bw);
                    let a_u32 = u32::from_be_bytes(*aw);
                    if b_u32 != a_u32 {
                        let b_f32 = f32::from_bits(b_u32);
                        let a_f32 = f32::from_bits(a_u32);
                        diffs.push(WordDiffEntry {
                            offset_hex: hex32(spec.addr.wrapping_add((word_idx * 4) as u32)),
                            before_u32_hex: hex32(b_u32),
                            after_u32_hex: hex32(a_u32),
                            before_f32: b_f32.is_finite().then_some(b_f32),
                            after_f32: a_f32.is_finite().then_some(a_f32),
                        });
                    }
                }
                (Some(sha), Some(encode_hex(&after_bytes)), changed, diffs)
            } else {
                (None, None, 0, Vec::new())
            };

        watches.push(WatchRangeReport {
            label: spec.label.clone(),
            addr_hex: hex32(spec.addr),
            len: spec.len,
            before_sha256_hex,
            after_sha256_hex,
            changed_bytes,
            before_hex: encode_hex(&before_bytes),
            after_hex,
            word_diffs,
        });
    }

    Ok(RdramWatchReport {
        schema: RDRAM_WATCH_SCHEMA_V1.to_owned(),
        layout,
        watches,
    })
}

// ============================================================================
// 4. `scan-hooks` — Automated Projection & HUD Matrix / TexRect Finder
// ============================================================================

/// Observed guest function-call record for perspective-builder discovery.
///
/// Matches the standard N64 MIPS `guPerspectiveF(mf, perspNorm, fovy, aspect, near, far, scale)`
/// / `guPerspective`-family calling convention where `arg0_dest_vram` (`$a0`) is
/// the target matrix address and `aspect_bits` (`$a3` or f14) carries the
/// IEEE-754 aspect ratio.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectionCallRecord {
    #[serde(deserialize_with = "census::de_u32_hex_or_int")]
    pub callee_vram: u32,
    #[serde(deserialize_with = "census::de_u32_hex_or_int")]
    pub return_address: u32,
    #[serde(deserialize_with = "census::de_u32_hex_or_int")]
    pub arg0_dest_vram: u32,
    #[serde(deserialize_with = "census::de_u32_hex_or_int")]
    pub aspect_bits: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectionHookCandidate {
    pub callee_vram_hex: String,
    pub projection_matrix_vram_hex: String,
    pub fixed_four_three_callers_hex: Vec<String>,
    pub dynamic_callers_hex: Vec<String>,
    pub total_calls: usize,
    pub fixed_four_three_calls: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MatrixProjectionKind {
    Perspective,
    OrthographicHud,
    Other,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MatrixCandidate {
    pub dl_addr_hex: String,
    pub matrix_addr_hex: String,
    pub kind: MatrixProjectionKind,
    pub m00: f32,
    pub m11: f32,
    pub m30: f32,
    pub m31: f32,
    pub m23: f32,
    pub m33: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inferred_aspect: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ortho_width: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ortho_height: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HudTexRectCandidate {
    pub dl_addr_hex: String,
    pub ulx: f32,
    pub uly: f32,
    pub lrx: f32,
    pub lry: f32,
    pub width: f32,
    pub height: f32,
    pub dsdx_hex: Option<String>,
    pub dtdy_hex: Option<String>,
    pub anchor: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HudTexRectCluster {
    pub uly: f32,
    pub lry: f32,
    pub height: f32,
    pub count: usize,
    pub rect_dl_addrs_hex: Vec<String>,
    pub x_positions: Vec<f32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScanHooksReport {
    pub schema: String,
    /// Number of inputs skipped because their physical root was already scanned.
    #[serde(default)]
    pub deduplicated_roots: usize,
    pub layout: RdramLayout,
    pub projection_builders: Vec<ProjectionHookCandidate>,
    pub perspective_matrices: Vec<MatrixCandidate>,
    pub orthographic_hud_matrices: Vec<MatrixCandidate>,
    pub hud_texrects: Vec<HudTexRectCandidate>,
    pub hud_texrect_clusters: Vec<HudTexRectCluster>,
}

/// Decode one element of a packed N64 64-byte s15.16 matrix (8 words of signed
/// 16-bit integer pairs followed by 8 words of unsigned 16-bit fractional pairs).
pub fn decode_n64_matrix_s15_16(
    rdram: &[u8],
    phys: usize,
    layout: RdramLayout,
) -> Result<[f32; 16], InspectError> {
    let mut out = [0.0f32; 16];
    for (index, slot) in out.iter_mut().enumerate() {
        let word_off = phys + (index / 2) * 4;
        let shift = if index % 2 == 0 { 16 } else { 0 };
        let int_word = read_u32_layout(rdram, word_off, layout)?;
        let frac_word = read_u32_layout(rdram, word_off + 32, layout)?;
        let int_part = (int_word >> shift) & 0xFFFF;
        let frac_part = (frac_word >> shift) & 0xFFFF;
        let fixed = ((int_part << 16) | frac_part) as i32;
        *slot = (fixed as f32) / 65_536.0;
    }
    Ok(out)
}

fn classify_matrix(dl_addr: u32, matrix_phys: usize, m: [f32; 16]) -> MatrixCandidate {
    let eps = 0.01f32;
    let off_diag_zero = m[1].abs() < eps
        && m[2].abs() < eps
        && m[3].abs() < eps
        && m[4].abs() < eps
        && m[6].abs() < eps
        && m[7].abs() < eps
        && m[8].abs() < eps
        && m[9].abs() < eps;

    let (kind, inferred_aspect, ortho_width, ortho_height) =
        if off_diag_zero && m[15].abs() < eps && (m[11] + 1.0).abs() < 0.05 && m[0].abs() > eps {
            let aspect = (m[5] / m[0]).abs();
            (MatrixProjectionKind::Perspective, Some(aspect), None, None)
        } else if off_diag_zero
            && (m[15] - 1.0).abs() < eps
            && m[11].abs() < eps
            && m[0].abs() > 1e-4
            && m[5].abs() > 1e-4
        {
            let w = (2.0 / m[0]).abs();
            let h = (2.0 / m[5]).abs();
            let is_hud = (160.0..=1024.0).contains(&w) && (120.0..=720.0).contains(&h);
            let k = if is_hud {
                MatrixProjectionKind::OrthographicHud
            } else {
                MatrixProjectionKind::Other
            };
            (k, None, Some(w), Some(h))
        } else {
            (MatrixProjectionKind::Other, None, None, None)
        };

    MatrixCandidate {
        dl_addr_hex: hex32(dl_addr),
        matrix_addr_hex: hex32(matrix_phys as u32),
        kind,
        m00: m[0],
        m11: m[5],
        m30: m[12],
        m31: m[13],
        m23: m[11],
        m33: m[15],
        inferred_aspect,
        ortho_width,
        ortho_height,
    }
}

fn classify_anchor(ulx: f32, uly: f32, lrx: f32, lry: f32) -> &'static str {
    let cx = (ulx + lrx) * 0.5;
    let cy = (uly + lry) * 0.5;
    let v = if cy < 80.0 {
        "Top"
    } else if cy > 160.0 {
        "Bottom"
    } else {
        "Middle"
    };
    let h = if cx < 106.0 {
        "Left"
    } else if cx > 214.0 {
        "Right"
    } else {
        "Center"
    };
    match (v, h) {
        ("Top", "Left") => "TopLeft",
        ("Top", "Center") => "TopCenter",
        ("Top", "Right") => "TopRight",
        ("Bottom", "Left") => "BottomLeft",
        ("Bottom", "Center") => "BottomCenter",
        ("Bottom", "Right") => "BottomRight",
        ("Middle", "Left") => "MiddleLeft",
        ("Middle", "Right") => "MiddleRight",
        _ => "Center",
    }
}

pub fn scan_hooks(
    rdram: &[u8],
    dl_roots: &[u32],
    call_trace: &[ProjectionCallRecord],
    layout: RdramLayout,
) -> Result<ScanHooksReport, InspectError> {
    validate_rdram_layout_len(rdram, layout)?;
    let mut remaining_entries = MAX_HOOK_REPORT_ENTRIES;
    let mut reserve_entries = |count| {
        remaining_entries = remaining_entries
            .checked_sub(count)
            .ok_or(InspectError::HookReportBudgetExceeded)?;
        Ok::<(), InspectError>(())
    };

    // 1. Analyze observed projection-builder call trace.
    let mut grouped: BTreeMap<(u32, u32), Vec<&ProjectionCallRecord>> = BTreeMap::new();
    for rec in call_trace {
        grouped
            .entry((rec.callee_vram, rec.arg0_dest_vram))
            .or_default()
            .push(rec);
    }

    let mut projection_builders = Vec::new();
    for ((callee, dest), records) in grouped {
        let mut caller_aspects: BTreeMap<u32, BTreeSet<u32>> = BTreeMap::new();
        let mut fixed_calls = 0usize;
        for rec in &records {
            caller_aspects
                .entry(rec.return_address)
                .or_default()
                .insert(rec.aspect_bits);
            if rec.aspect_bits == FOUR_THREE_BITS {
                fixed_calls += 1;
            }
        }
        if fixed_calls == 0 {
            continue;
        }
        reserve_entries(1 + caller_aspects.len())?;
        let mut fixed_callers = Vec::new();
        let mut dynamic_callers = Vec::new();
        for (ra, aspects) in caller_aspects {
            if aspects.len() == 1 && aspects.contains(&FOUR_THREE_BITS) {
                fixed_callers.push(hex32(ra));
            } else {
                dynamic_callers.push(hex32(ra));
            }
        }
        projection_builders.push(ProjectionHookCandidate {
            callee_vram_hex: hex32(callee),
            projection_matrix_vram_hex: hex32(dest),
            fixed_four_three_callers_hex: fixed_callers,
            dynamic_callers_hex: dynamic_callers,
            total_calls: records.len(),
            fixed_four_three_calls: fixed_calls,
        });
    }

    // 2. Walk every provided F3DEX2 display list root to discover projection /
    //    orthographic HUD matrices and HUD `G_TEXRECT` clusters.
    let mut perspective_matrices = Vec::new();
    let mut orthographic_hud_matrices = Vec::new();
    let mut hud_texrects = Vec::new();

    let mut seen_roots = BTreeSet::new();
    let mut remaining_commands = MAX_DL_COMMANDS;
    for &root in dl_roots {
        let physical = physical_offset(root).ok_or(InspectError::OutOfBounds {
            addr: root,
            len: 8,
            rdram_len: rdram.len(),
        })?;
        if !seen_roots.insert(physical) {
            continue;
        }
        let dl = dump_dl_with_budget(
            rdram,
            physical as u32,
            None,
            DlMode::F3dex2,
            layout,
            &mut remaining_commands,
        )?;
        let cmds = &dl.commands;
        for (i, cmd) in cmds.iter().enumerate() {
            let w0 = parse_u32_hex_or_dec(&cmd.w0_hex)?;
            let w1 = parse_u32_hex_or_dec(&cmd.w1_hex)?;
            let op = (w0 >> 24) as u8;
            let dl_addr = parse_u32_hex_or_dec(&cmd.addr_hex)?;

            if op == G_MTX {
                let params = (w0 & 0xFF) as u8;
                let is_projection = (params & G_MTX_PROJECTION) != 0;
                if is_projection {
                    if let Some(mtx_phys) = cmd
                        .target_addr_hex
                        .as_deref()
                        .and_then(|s| parse_u32_hex_or_dec(s).ok())
                        .map(|a| a as usize)
                    {
                        if mtx_phys + 64 <= rdram.len() {
                            let m = decode_n64_matrix_s15_16(rdram, mtx_phys, layout)?;
                            let candidate = classify_matrix(dl_addr, mtx_phys, m);
                            match candidate.kind {
                                MatrixProjectionKind::Perspective => {
                                    reserve_entries(1)?;
                                    perspective_matrices.push(candidate)
                                }
                                MatrixProjectionKind::OrthographicHud => {
                                    reserve_entries(1)?;
                                    orthographic_hud_matrices.push(candidate)
                                }
                                MatrixProjectionKind::Other => {}
                            }
                        }
                    }
                }
            } else if op == G_TEXRECT || op == G_TEXRECTFLIP {
                let lrx = ((w0 >> 12) & 0x0FFF) as f32 / 4.0;
                let lry = (w0 & 0x0FFF) as f32 / 4.0;
                let ulx = ((w1 >> 12) & 0x0FFF) as f32 / 4.0;
                let uly = (w1 & 0x0FFF) as f32 / 4.0;
                let width = (lrx - ulx).max(0.0);
                let height = (lry - uly).max(0.0);

                // Inspect trailing G_RDPHALF_2 (0xF1) for dsdx/dtdy when present.
                let mut dsdx_hex = None;
                let mut dtdy_hex = None;
                for follow in cmds.iter().skip(i + 1).take(2) {
                    let fw0 = parse_u32_hex_or_dec(&follow.w0_hex)?;
                    let fw1 = parse_u32_hex_or_dec(&follow.w1_hex)?;
                    if ((fw0 >> 24) as u8) == G_RDPHALF_2 {
                        dsdx_hex = Some(format!("0x{:04x}", (fw1 >> 16) & 0xFFFF));
                        dtdy_hex = Some(format!("0x{:04x}", fw1 & 0xFFFF));
                        break;
                    }
                }

                // Filter out full-screen background blits when identifying HUD elements.
                if width > 0.0 && height > 0.0 && !(width >= 300.0 && height >= 200.0) {
                    reserve_entries(1)?;
                    hud_texrects.push(HudTexRectCandidate {
                        dl_addr_hex: hex32(dl_addr),
                        ulx,
                        uly,
                        lrx,
                        lry,
                        width,
                        height,
                        dsdx_hex,
                        dtdy_hex,
                        anchor: classify_anchor(ulx, uly, lrx, lry).to_owned(),
                    });
                }
            }
        }
    }

    // Group aligned HUD texrects sharing the same (uly, lry) band (in quarter-pixel units).
    let mut bands: BTreeMap<(u32, u32), Vec<&HudTexRectCandidate>> = BTreeMap::new();
    for rect in &hud_texrects {
        let key = (
            (rect.uly * 4.0).round() as u32,
            (rect.lry * 4.0).round() as u32,
        );
        bands.entry(key).or_default().push(rect);
    }
    let mut hud_texrect_clusters = Vec::new();
    for ((uly_q, lry_q), group) in bands {
        if group.len() >= 2 {
            let uly = uly_q as f32 / 4.0;
            let lry = lry_q as f32 / 4.0;
            reserve_entries(1 + 2 * group.len())?;
            hud_texrect_clusters.push(HudTexRectCluster {
                uly,
                lry,
                height: lry - uly,
                count: group.len(),
                rect_dl_addrs_hex: group.iter().map(|r| r.dl_addr_hex.clone()).collect(),
                x_positions: group.iter().map(|r| r.ulx).collect(),
            });
        }
    }

    Ok(ScanHooksReport {
        schema: SCAN_HOOKS_SCHEMA_V1.to_owned(),
        deduplicated_roots: dl_roots.len() - seen_roots.len(),
        layout,
        projection_builders,
        perspective_matrices,
        orthographic_hud_matrices,
        hud_texrects,
        hud_texrect_clusters,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_word_native(rdram: &mut [u8], phys: usize, value: u32) {
        rdram[phys..phys + 4].copy_from_slice(&value.to_ne_bytes());
    }

    fn write_cmd(rdram: &mut [u8], phys: usize, w0: u32, w1: u32) {
        write_word_native(rdram, phys, w0);
        write_word_native(rdram, phys + 4, w1);
    }

    fn write_s15_16_matrix(rdram: &mut [u8], phys: usize, elems: [i32; 16]) {
        for pair in 0..8 {
            let a = elems[pair * 2] as u32;
            let b = elems[pair * 2 + 1] as u32;
            let int_word = (a & 0xFFFF_0000) | ((b >> 16) & 0xFFFF);
            let frac_word = ((a & 0xFFFF) << 16) | (b & 0xFFFF);
            write_word_native(rdram, phys + pair * 4, int_word);
            write_word_native(rdram, phys + 32 + pair * 4, frac_word);
        }
    }

    /// Content-free synthetic regression test modeling WM2000's measured
    /// geometry (zero ROM bytes). Proves `scan_hooks` automatically recovers:
    /// - projection builder `0x80030B40`
    /// - fixed 4:3 callers `0x8000D6C0` and `0x8000D8B4` (excluding dynamic caller `0x8000DB54`)
    /// - shared projection matrix `0x8005AA40`
    /// - all 5 HUD clock `G_TEXRECT`s grouped into one 5-element cluster
    /// - all 4 orthographic meter matrices (`480x240`, `tx = -1`, `ty = 1`).
    #[test]
    fn scan_hooks_recovers_wm2000_measured_projection_and_hud_geometry_synthetically() {
        let mut rdram = vec![0u8; 0x0020_0000];

        // 1. Synthetic call trace modeling the two fixed 4:3 callers and one
        //    dynamic-aspect caller of `0x80030B40` writing `0x8005AA40`.
        let four_three = (4.0f32 / 3.0).to_bits();
        let call_trace = vec![
            ProjectionCallRecord {
                callee_vram: 0x8003_0B40,
                return_address: 0x8000_D6C0,
                arg0_dest_vram: 0x8005_AA40,
                aspect_bits: four_three,
            },
            ProjectionCallRecord {
                callee_vram: 0x8003_0B40,
                return_address: 0x8000_D8B4,
                arg0_dest_vram: 0x8005_AA40,
                aspect_bits: four_three,
            },
            ProjectionCallRecord {
                callee_vram: 0x8003_0B40,
                return_address: 0x8000_DB54,
                arg0_dest_vram: 0x8005_AA40,
                aspect_bits: (1.5f32).to_bits(),
            },
            ProjectionCallRecord {
                callee_vram: 0x8003_0B40,
                return_address: 0x8000_D6C0,
                arg0_dest_vram: 0x8005_AA40,
                aspect_bits: four_three,
            },
        ];

        // 2. Write a synthetic 4:3 perspective matrix at `0x0005_AA40` (KSEG0 `0x8005_AA40`).
        const ONE: i32 = 1 << 16;
        let persp_phys = 0x0005_AA40usize;
        let f_y = (2.414_213_5f32 * (ONE as f32)).round() as i32;
        let f_x = ((2.414_213_5f32 / (4.0 / 3.0)) * (ONE as f32)).round() as i32;
        write_s15_16_matrix(
            &mut rdram,
            persp_phys,
            [
                f_x,
                0,
                0,
                0,
                0,
                f_y,
                0,
                0,
                0,
                0,
                -ONE,
                -ONE,
                0,
                0,
                -2 * ONE,
                0,
            ],
        );

        // 3. Build 5 synthetic clock-glyph sub-display-lists (`x = 204, 219, 232, 245, 260`).
        let clock_x: [u32; 5] = [204, 219, 232, 245, 260];
        let mut clock_dl_addrs = [0u32; 5];
        for (i, &x) in clock_x.iter().enumerate() {
            let dl_base = 0x0008_0000 + i * 0x100;
            clock_dl_addrs[i] = dl_base as u32;
            let ulx_q = x * 4;
            let lrx_q = ulx_q + 64; // 16px wide
            let uly_q = 0x340u32; // y = 208.0
            let lry_q = 0x380u32; // y = 224.0
            write_cmd(
                &mut rdram,
                dl_base,
                0xE400_0000 | (lrx_q << 12) | lry_q,
                (ulx_q << 12) | uly_q,
            );
            write_cmd(&mut rdram, dl_base + 8, 0xE100_0000, 0xFFF0_FFF0);
            write_cmd(&mut rdram, dl_base + 16, 0xF100_0000, 0x0400_0400);
            write_cmd(&mut rdram, dl_base + 24, 0xDF00_0000, 0);
        }

        // 4. Write 4 synthetic orthographic health-meter matrices (480x240, tx=-1, ty=1).
        let mut meter_mtx_addrs = [0u32; 4];
        for (i, slot) in meter_mtx_addrs.iter_mut().enumerate() {
            let mtx_phys = 0x0009_0000 + i * 0x80;
            *slot = mtx_phys as u32;
            write_s15_16_matrix(
                &mut rdram,
                mtx_phys,
                [
                    2 * ONE / 480,
                    0,
                    0,
                    0,
                    0,
                    -2 * ONE / 240,
                    0,
                    0,
                    0,
                    0,
                    ONE,
                    0,
                    -ONE,
                    ONE,
                    0,
                    ONE,
                ],
            );
        }

        // 5. Build root F3DEX2 display list referencing perspective matrix, 5 clock DLs,
        //    and 4 orthographic meter matrices.
        let root_dl = 0x0007_0000usize;
        let mut cur = root_dl;
        // Load 3D perspective projection matrix (`0x8005AA40`).
        write_cmd(&mut rdram, cur, 0xDC38_000E, 0x8005_AA40);
        cur += 8;
        // Call the 5 HUD clock display lists.
        for &child in &clock_dl_addrs {
            write_cmd(&mut rdram, cur, 0xDE00_0000, child);
            cur += 8;
        }
        // Load the 4 orthographic meter projection matrices.
        for &mtx in &meter_mtx_addrs {
            write_cmd(&mut rdram, cur, 0xDC38_000E, mtx);
            cur += 8;
        }
        write_cmd(&mut rdram, cur, 0xE900_0000, 0);
        cur += 8;
        write_cmd(&mut rdram, cur, 0xDF00_0000, 0);

        let report = scan_hooks(
            &rdram,
            &[root_dl as u32],
            &call_trace,
            RdramLayout::WordNative,
        )
        .expect("scan_hooks");

        assert_eq!(report.schema, SCAN_HOOKS_SCHEMA_V1);

        // Recovered projection builder `0x80030B40`, matrix `0x8005AA40`, and
        // exact fixed 4:3 callers `0x8000D6C0` & `0x8000D8B4` (excluding `0x8000DB54`).
        assert_eq!(report.projection_builders.len(), 1);
        let builder = &report.projection_builders[0];
        assert_eq!(builder.callee_vram_hex, "0x80030b40");
        assert_eq!(builder.projection_matrix_vram_hex, "0x8005aa40");
        assert_eq!(
            builder.fixed_four_three_callers_hex,
            vec!["0x8000d6c0".to_owned(), "0x8000d8b4".to_owned()]
        );
        assert_eq!(builder.dynamic_callers_hex, vec!["0x8000db54".to_owned()]);

        // Recovered 3D perspective matrix at `0x0005aa40` with inferred ~4:3 aspect.
        assert_eq!(report.perspective_matrices.len(), 1);
        assert_eq!(report.perspective_matrices[0].matrix_addr_hex, "0x0005aa40");
        let aspect = report.perspective_matrices[0].inferred_aspect.unwrap();
        assert!((aspect - 4.0 / 3.0).abs() < 0.02, "aspect={aspect}");

        // Recovered all 5 HUD clock `G_TEXRECT`s grouped into one cluster.
        assert_eq!(report.hud_texrects.len(), 5);
        assert_eq!(report.hud_texrect_clusters.len(), 1);
        assert_eq!(report.hud_texrect_clusters[0].count, 5);
        assert_eq!(
            report.hud_texrect_clusters[0].x_positions,
            vec![204.0, 219.0, 232.0, 245.0, 260.0]
        );

        // Recovered all 4 orthographic health-meter matrices (`480x240`).
        assert_eq!(report.orthographic_hud_matrices.len(), 4);
        for (i, mtx) in report.orthographic_hud_matrices.iter().enumerate() {
            assert_eq!(mtx.matrix_addr_hex, hex32(meter_mtx_addrs[i]));
            assert!((mtx.ortho_width.unwrap() - 480.0).abs() < 2.0);
            assert!((mtx.ortho_height.unwrap() - 240.0).abs() < 2.0);
            assert!((mtx.m30 + 1.0).abs() < 0.01);
            assert!((mtx.m31 - 1.0).abs() < 0.01);
        }

        // JSON serialization is deterministic across repeated runs.
        let json_a = serde_json::to_string_pretty(&report).unwrap();
        let report_b = scan_hooks(
            &rdram,
            &[root_dl as u32],
            &call_trace,
            RdramLayout::WordNative,
        )
        .unwrap();
        let json_b = serde_json::to_string_pretty(&report_b).unwrap();
        assert_eq!(json_a, json_b);
    }

    #[test]
    fn scan_deduplicates_repeated_roots_and_physical_aliases() {
        let mut mem = vec![0; 24];
        write_cmd(&mut mem, 8, 0xe400_4004, 0);
        write_cmd(&mut mem, 16, 0xdf00_0000, 0);
        let mut roots = vec![8; 1022];
        roots.extend([0x8000_0008, 0xa000_0008]);
        let report = scan_hooks(&mem, &roots, &[], RdramLayout::WordNative).unwrap();
        assert_eq!(report.hud_texrects.len(), 1);
        assert!(report.hud_texrect_clusters.is_empty());
        assert_eq!(
            serde_json::to_value(report).unwrap()["deduplicated_roots"],
            1023
        );
    }

    #[test]
    fn scan_command_budget_is_shared_across_roots() {
        let mut mem = vec![0; (MAX_DL_COMMANDS + 1) * 8];
        write_cmd(&mut mem, (MAX_DL_COMMANDS / 2 - 1) * 8, 0xdf00_0000, 0);
        write_cmd(&mut mem, MAX_DL_COMMANDS * 8, 0xdf00_0000, 0);
        let second_root = (MAX_DL_COMMANDS / 2 * 8) as u32;
        assert!(matches!(
            scan_hooks(&mem, &[0, second_root], &[], RdramLayout::WordNative),
            Err(InspectError::CommandBudgetExceeded { .. })
        ));
    }

    #[test]
    fn scan_entry_budget_includes_reports_from_distinct_roots() {
        let mut mem = vec![0; 4098 * 8];
        for index in 0..4098 {
            let w0 = if index == 2048 || index == 4097 {
                0xdf00_0000
            } else {
                0xe400_4004
            };
            write_cmd(&mut mem, index * 8, w0, 0);
        }
        let result = scan_hooks(&mem, &[0, 2049 * 8], &[], RdramLayout::WordNative);
        assert!(result
            .err()
            .is_some_and(|err| err.to_string().contains("report entry budget")));
    }

    #[test]
    fn tmem_load_requires_a_resolved_in_bounds_source() {
        let mut mem = vec![0; 32];
        for mode in [DlMode::F3dex2, DlMode::RawRdp] {
            write_cmd(&mut mem, 16, 0xf300_0000, 0);
            write_cmd(&mut mem, 24, 0xdf00_0000, 0);
            for addr in [0, 0x8080_0000, 32, 0x0100_0000] {
                write_cmd(&mut mem, 8, 0xfd00_0000, addr);
                let result = dump_tmem_textures(&mem, 8, Some(32), mode, RdramLayout::WordNative);
                if addr == 0 {
                    let texture = &result.unwrap().textures[0];
                    assert_eq!(texture.dram_addr_hex, hex32(0));
                    assert_eq!(texture.sha256_hex, encode_hex(&Sha256::digest([0])));
                } else {
                    assert!(
                        matches!(result, Err(InspectError::OutOfBounds { addr: a, .. }) if a == addr)
                    );
                }
            }
        }
        write_cmd(&mut mem, 0, 0xdb06_0004, 0x8000_0000);
        write_cmd(&mut mem, 8, 0xfd00_0000, 0x0100_0004);
        let segmented =
            dump_tmem_textures(&mem, 0, None, DlMode::F3dex2, RdramLayout::WordNative).unwrap();
        assert_eq!(segmented.textures[0].dram_addr_hex, hex32(4));
        write_cmd(&mut mem, 8, 0xfd10_0000, 31);
        assert!(matches!(
            dump_tmem_textures(&mem, 0, None, DlMode::F3dex2, RdramLayout::WordNative),
            Err(InspectError::OutOfBounds {
                addr: 31,
                len: 2,
                ..
            })
        ));
    }

    #[test]
    fn tmem_tile_hashes_only_selected_rows_in_load_order() {
        for mode in [DlMode::F3dex2, DlMode::RawRdp] {
            let mut mem = [0; 80];
            let op_mask = if mode == DlMode::RawRdp {
                0x3fff_ffff
            } else {
                u32::MAX
            };
            write_cmd(&mut mem, 0, 0xfd10_0007 & op_mask, 0x38);
            write_cmd(&mut mem, 8, 0xf400_0000 & op_mask, 4);
            write_word_native(&mut mem, 0x38, 0x1122_ddee);
            write_word_native(&mut mem, 0x48, 0x3344_ddee);
            let dump = |mem: &[u8]| {
                dump_tmem_textures(mem, 0, Some(16), mode, RdramLayout::WordNative)
                    .unwrap()
                    .textures
                    .remove(0)
            };
            let first = dump(&mem);
            write_word_native(&mut mem, 0x48, 0x5566_ddee);
            let second = dump(&mem);
            assert_ne!(first.sha256_hex, second.sha256_hex);
            assert_eq!(second.byte_len, 4);
            assert_eq!(
                second.sha256_hex,
                encode_hex(&Sha256::digest([0x11, 0x22, 0x55, 0x66]))
            );
        }
    }

    #[test]
    fn tmem_tile_rejects_a_second_row_outside_the_snapshot() {
        let mut mem = [0; 64];
        write_cmd(&mut mem, 0, 0xfd10_0007, 0x38);
        write_cmd(&mut mem, 8, 0xf400_0000, 4);
        for mode in [DlMode::F3dex2, DlMode::RawRdp] {
            assert!(matches!(
                dump_tmem_textures(&mem, 0, Some(16), mode, RdramLayout::WordNative),
                Err(InspectError::OutOfBounds {
                    addr: 0x48,
                    len: 2,
                    rdram_len: 64
                })
            ));
        }
    }

    #[test]
    fn tmem_tile_uses_image_size_and_origin_for_packed_row_ranges() {
        let mut mem = [0; 80];
        // Five-wide I4 image, RGBA32 tile, inclusive (2,1)..(3,2).
        write_cmd(&mut mem, 0, 0xfd80_0004, 64);
        write_cmd(&mut mem, 8, 0xf518_0000, 0);
        write_cmd(&mut mem, 16, 0xf400_8004, 0x0000_c008);
        write_word_native(&mut mem, 64, 0xaabb_ccdd);
        write_word_native(&mut mem, 68, 0xeeff_0011);
        let report =
            dump_tmem_textures(&mem, 0, Some(24), DlMode::F3dex2, RdramLayout::WordNative).unwrap();
        let texture = &report.textures[0];
        assert_eq!(
            texture.sha256_hex,
            encode_hex(&Sha256::digest([0xdd, 0xee, 0x00]))
        );
        assert_eq!((texture.width, texture.height, texture.byte_len), (2, 2, 3));
        assert_eq!((texture.format.as_str(), texture.size_bits), ("I", 4));
    }

    #[test]
    fn tmem_unused_invalid_source_can_be_replaced_before_load() {
        for mode in [DlMode::F3dex2, DlMode::RawRdp] {
            for bad_addr in [40, 0x0100_0010] {
                let mut mem = [0; 32];
                write_cmd(&mut mem, 0, 0xfd10_0000, bad_addr);
                write_cmd(&mut mem, 8, 0xfd10_0000, 0);
                write_cmd(&mut mem, 16, 0xf300_0000, 1 << 12);
                write_cmd(&mut mem, 24, 0xf000_0000, 1 << 14);
                let report =
                    dump_tmem_textures(&mem, 0, Some(32), mode, RdramLayout::WordNative).unwrap();
                assert_eq!(report.texture_count, 2);
                for texture in report.textures {
                    assert_eq!(texture.byte_len, 4);
                    assert_eq!(
                        texture.sha256_hex,
                        encode_hex(&Sha256::digest([0xfd, 0x10, 0, 0]))
                    );
                }
            }
        }
    }

    #[test]
    fn tmem_dump_and_rdram_watch_produce_deterministic_structured_reports() {
        let mut rdram_before = vec![0u8; 0x8000];
        // Write a 4x4 RGBA16 texture at 0x2000 (32 bytes).
        for i in 0..8 {
            write_word_native(&mut rdram_before, 0x2000 + i * 4, 0xF801_07C1);
        }
        // Display list at 0x1000: SETTIMG -> SETTILE -> LOADTILE -> ENDDL.
        write_cmd(
            &mut rdram_before,
            0x1000,
            (u32::from(G_SETTIMG) << 24) | (2 << 19) | 3,
            0x0000_2000,
        );
        write_cmd(
            &mut rdram_before,
            0x1008,
            (u32::from(G_SETTILE) << 24) | (2 << 19) | (1 << 9),
            0,
        );
        write_cmd(
            &mut rdram_before,
            0x1010,
            u32::from(G_LOADTILE) << 24,
            ((3 << 2) << 12) | (3 << 2),
        );
        write_cmd(&mut rdram_before, 0x1018, u32::from(G_ENDDL) << 24, 0);

        let tmem = dump_tmem_textures(
            &rdram_before,
            0x1000,
            None,
            DlMode::F3dex2,
            RdramLayout::WordNative,
        )
        .unwrap();
        assert_eq!(tmem.schema, TMEM_DUMP_SCHEMA_V1);
        assert_eq!(tmem.texture_count, 1);
        assert_eq!(tmem.textures[0].dram_addr_hex, "0x00002000");
        assert_eq!(tmem.textures[0].format, "RGBA");
        assert_eq!(tmem.textures[0].size_bits, 16);
        assert_eq!(tmem.textures[0].width, 4);
        assert_eq!(tmem.textures[0].height, 4);
        assert_eq!(tmem.textures[0].byte_len, 32);

        // Mutate one u32 in `rdram_after` and verify `rdram-watch` catches exact word diff.
        let mut rdram_after = rdram_before.clone();
        write_word_native(&mut rdram_after, 0x3004, (16.0f32 / 9.0).to_bits());
        let spec = WatchSpec::parse("0x3000:16:aspect").unwrap();
        let watch = inspect_rdram_watches(
            &rdram_before,
            Some(&rdram_after),
            &[spec],
            RdramLayout::WordNative,
        )
        .unwrap();
        assert_eq!(watch.schema, RDRAM_WATCH_SCHEMA_V1);
        assert_eq!(watch.watches.len(), 1);
        assert_eq!(watch.watches[0].changed_bytes, 4);
        assert_eq!(watch.watches[0].word_diffs.len(), 1);
        assert_eq!(watch.watches[0].word_diffs[0].offset_hex, "0x00003004");
        assert!((watch.watches[0].word_diffs[0].after_f32.unwrap() - 16.0 / 9.0).abs() < 1e-5);
    }
}
