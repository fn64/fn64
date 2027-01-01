//! Whole-ROM CPU-recompilation gate for any ROM automatic discovery accepts.
//!
//! `gate_wm2000_recompile` certifies one hand-configured game: its bank count,
//! boot geometry, overlay family, and shard graph are constants. This gate
//! makes the same certification generic — every input comes from
//! `run_discovery_auto`, so a ROM nobody has studied is admitted on exactly
//! the terms a studied one is.
//!
//! The certification is: every proven physical bank with admitted blocks is
//! packed with digest-bound block geometry, emitted as Rust through the dense
//! shard emitter, compiled by a real `rustc`, and probed at arbitrary guest PCs
//! — plus the execution-closure scoreboard. Only static unbacked-target
//! faults are deducted from its unsupported count (docs/DISCOVER-PLAN.md).
//! Non-`boot` overlay banks with zero proven
//! or installed blocks are explicitly recorded in `unreached_overlay_banks` and
//! skipped (matching `gate_closure`), while `boot` returning `NoProvenBlocks`
//! remains strictly fatal.
//!
//! Captured runs with unsupported destinations emit the source digest and
//! refusal report but skip compilation and arbitrary-PC execution.
//!
//! This is a CPU-recompilation milestone, not a booting game: RSP audio and
//! RDP graphics are separate runtime subsystems, and the boot harness needs
//! host-binding recognizers this gate never consults.
//!
//! Environment:
//! * `FN64_DISCOVER_ROM` — the ROM to certify (required).
//! * `FN64_BOOT_CAPTURE_RECEIPT` — optional `BootCaptureReceiptV1` JSON path (`#765`).
//! * `FN64_CARGO_ARTIFACTS` — JSON messages from the Cargo build of this binary.
//! * `FN64_RECOMPILE_REPORT` — optional content-free JSON receipt path.
//! * `FN64_RECOMPILE_JOBS` — optional cap on concurrent shard `rustc`
//!   processes (default: available parallelism, reserving 2 cores above 8).
//!   Direct `rustc` spawns do not share Cargo's job limit, so corpus sweeps set this.

pub(super) mod build_profile;
mod c_object;
mod called_functions;
mod cargo_artifacts;
pub(crate) mod diagnose_boot_pi_dma;
mod driver_cache;
#[cfg(test)]
mod elf_tests;
pub(super) mod field_probe;
mod overlay_banks;
mod unsupported_summary;

use build_profile::{BuildProfile, CompilerFlags};
use unsupported_summary::{
    summarize_blocking_unsupported, UnsupportedDestinationReasonsSummaryV1,
};
use fn64_cpu_runtime::execution::{BankId, UnbackedFetchRegion};
use fn64_cpu_runtime_codegen::{
    emit_dense_bank_shard_runner_function_with_guarded_exits, DenseBankShardInput, LinkCallLowering,
};
use fn64_discover::banks::{
    validate_resident_boot_prefix_trim_with_overwrites,
    validate_static_boot_tail_trim_with_rom_spans, BootRomSpan, OverlaySlice, BOOT_BANK,
};
use fn64_discover::block_pack::{
    emit_validated_block_pack_v3_with_cache, materialize_block_pack_with_facts, BlockPackError,
    BlockPackV1, MaterializedPackedBank, BLOCK_PACK_SCHEMA_V2, BLOCK_PACK_SCHEMA_V3,
};
#[cfg(test)]
use fn64_discover::boot_capture::admit_boot_capture_receipt_reconciled;
use fn64_discover::boot_capture::{
    admit_boot_capture_with_pi_generations_and_cache, validate_boot_capture_receipt,
    BootCaptureBankV1, BootCaptureObservationV1, BootCaptureReceiptV1, BootCaptureViCadenceV2,
    BootInputScheduleV1, RspLaunchPolicyV1,
};
use fn64_discover::catalog_transfer_fixed_point::{
    compose_catalog_bound_direct_transfer_fixed_point_v1,
    compose_catalog_bound_direct_transfer_fixed_point_with_boot_captures_v1,
    CatalogTransferFixedPointLimitsV1,
};
use fn64_discover::closure::{
    classified_destinations, guarded_unmapped_exits_v1, scoreboard, unbacked_target_stubs,
    unsupported_destination_audit_v1, BankCodeView, ClosureScoreboard, DestinationClass,
    GuardedUnmappedExitV1, UnbackedTargetStubs,
};
#[cfg(test)]
use fn64_discover::delta_vote::DeltaVoteConfig;
use fn64_discover::dense_aot_pack::{build_dense_aot_pack_v1, DenseAotGenerationInput};
use fn64_discover::facts::{FunctionEntryEvidence, ProofState};
use fn64_discover::generation_topology::{
    admitted_overlay_span_conflict_v1, build_generation_topology_v1,
    build_generation_topology_with_boot_captures_v1, ResidentSpanConflictV1,
};
use fn64_discover::materialized_image::MaterializedBackingSpanCacheV1;
use fn64_discover::overlay_load_mapping::{
    admitted_overlay_load_mappings_v1, arena_invalidation_ranges, per_slot_invalidation_ranges,
    proven_overlay_load_mappings_v1, OverlayLoadMappingV1,
};
use fn64_discover::overlay_recipe::{
    admitted_overlay_load_recipes_v1, OverlayLoadRecipeV1, OverlayRecipeError,
    OVERLAY_RECIPE_SCHEMA_V1,
};
use fn64_discover::overlay_regions::OverlayRecovery;
#[cfg(test)]
use fn64_discover::overlay_regions::{recover_overlay_regions, SearchConfig};
use fn64_discover::runtime_generation_catalog::{
    build_backed_dense_generation_catalog_v1,
    build_backed_dense_generation_catalog_with_boot_captures_v1,
};
use fn64_discover::snapshot::{
    compose_materialized_banks_validated_v2_with_limits, MaterializedBankInput,
    MultiBankCompositionLimits, ValidatedComposedSnapshotsV2,
};
use fn64_discover::{required_env_path, Fact, FactDb, RomAddressSpace};
#[cfg(test)]
use fn64_discover::DiscoveryStrategy;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

const MAX_ROM_BYTES: u64 = 128 * 1024 * 1024;

/// Maximum emitted-code words a single generated-runner compile unit may
/// hold (16 KiB of guest instructions). `rustc`'s compile time on the
/// generated dispatch match is superlinear in single-unit size: one 111 MB /
/// 1,886,522-line translation unit (Clay Fighter, unsharded) had not
/// finished `rustc -O` after 32 minutes. Bounding each `.rlib` compile unit
/// to 4,096 words splits medium and large ROMs cleanly across parallel
/// `rustc` workers without changing which words are emitted or what the
/// harness proves.
const MAX_COMPILE_UNIT_WORDS: usize = 4_096;

/// Maximum words a single emitted *function* may cover (8 KiB of guest
/// instructions; bounds one `fn`'s own `match pc {}` arm count, whereas
/// [`MAX_COMPILE_UNIT_WORDS`] bounds how many already-small functions one
/// `rustc` invocation compiles together).
///
/// `MAX_COMPILE_UNIT_WORDS` alone cannot fix compile time when a whole bank
/// is a single giant emitted function -- grouping compile units cannot
/// subdivide a function that was never split. Penny Racers is exactly this
/// case: one physical bank, 5,837 words, one `emit_materialized_bank_runner`
/// call previously produced one `match` with over a thousand arms, which hit
/// an LLVM `ConstraintEliminationPass` complexity cliff independent of how
/// many `rustc` invocations saw it. Splitting *emission* itself at 2,048
/// words -- before any function is generated, using the same
/// shard-before-emission idiom `gate_wm2000_recompile`'s dense-AOT path
/// already relies on -- keeps every emitted function well below that cliff
/// regardless of how large the source bank is.
const MAX_SHARD_WORDS: usize = 2_048;

/// Content-hashing salt for this gate's own resident-tail generation identity
/// (see `build_generation_topology_v1`'s doc comment on
/// `resident_tail_identity_domain`: any fixed, gate-distinguishing byte
/// string is correct). Distinct from `gate_wm2000_recompile`'s own constant
/// so the two gates' identity hashes can never collide.
const ROM_RECOMPILE_RESIDENT_TAIL_IDENTITY_DOMAIN_V1: &[u8] =
    b"fn64:rom-recompile-resident-tail-generation:v1:";

/// Text sections declared by the overlays' own load descriptors, by bank.
type TextExtents = BTreeMap<String, std::ops::Range<u32>>;

struct PhysicalBank {
    decoded: Option<std::sync::Arc<[u8]>>,
    bank: String,
    rom_start: u32,
    rom_end: u32,
    va_start: u32,
    va_end: u32,
}

impl PhysicalBank {
    /// Only direct copies have an affine cartridge offset for every PC.
    fn bytes<'a>(&'a self, rom: &'a fn64_discover::NormalizedRom) -> Option<&'a [u8]> {
        let bytes = match &self.decoded {
            Some(bytes) => bytes.as_ref(),
            None => rom
                .bytes
                .get(self.rom_start as usize..self.rom_end as usize)?,
        };
        bytes.get(..self.va_end.checked_sub(self.va_start)? as usize)
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "lowercase")]
enum GateInput {
    Cold,
    Capture,
}

fn report_input(receipt: Option<&BootCaptureReceiptV1>) -> (GateInput, u32) {
    match receipt {
        None => (GateInput::Cold, 0),
        Some(receipt) => (GateInput::Capture, receipt.rsp_modeled_tasks),
    }
}

fn report_input_schedule(receipt: Option<&BootCaptureReceiptV1>) -> Option<BootInputScheduleV1> {
    receipt
        .filter(|receipt| !receipt.input_schedule.is_neutral())
        .map(|receipt| receipt.input_schedule)
}

fn report_vi_cadence(receipt: Option<&BootCaptureReceiptV1>) -> Option<BootCaptureViCadenceV2> {
    receipt
        .filter(|receipt| !receipt.vi_cadence.is_legacy())
        .map(|receipt| receipt.vi_cadence)
}

/// Content-free certification receipt. No ROM bytes, no local paths.
#[derive(Debug, Serialize)]
struct RecompileReportV1 {
    schema: &'static str,
    schema_version: u32,
    normalized_rom_sha256: String,
    internal_name: String,
    banks: usize,
    emitted_banks: usize,
    unreached_overlay_banks: Vec<String>,
    pack_blocks: usize,
    pack_words: usize,
    emitted_code_bytes: usize,
    exact_aot_bytes: u64,
    block_aot_bytes: u64,
    dynamic_mips_destinations: u64,
    unsupported_destinations: u64,
    /// Bounded aggregate breakdown of blocking `unsupported_destinations` by
    /// `DestinationReason` and incoming edge kind (zero ROM titles/paths/hashes).
    #[serde(skip_serializing_if = "UnsupportedDestinationReasonsSummaryV1::is_empty")]
    unsupported_destination_reasons: UnsupportedDestinationReasonsSummaryV1,
    /// `outside_all_mappings` targets compiled as `stagea:impossible-target`
    /// and `stagea:absent-device-target` faults; not in `unsupported_destinations`.
    #[serde(skip_serializing_if = "is_zero")]
    impossible_target_stubs: u64,
    #[serde(skip_serializing_if = "is_zero")]
    absent_device_target_stubs: u64,
    /// `outside_all_mappings` targets strictly dominated by a zero-initialized,
    /// capture-unwritten resident-boot guard word and compiled to fail-closed
    /// `stagea:guarded-unmapped-exit` traps; not in `unsupported_destinations`.
    /// Omitted when zero so strict unconditional closure reports stay byte-identical.
    #[serde(skip_serializing_if = "is_zero")]
    guarded_unmapped_exits: u64,
    total_destinations: u64,
    gate_input: GateInput,
    /// RSP tasks completed by boot capture's capture-only model (`#765e`);
    /// Stage A reports these ROMs in a separate bucket.
    boot_capture_rsp_modeled_tasks: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    boot_capture_rsp_launch_policy: Option<RspLaunchPolicyV1>,
    /// Non-neutral deterministic port-0 input schedule used by V2 boot capture;
    /// omitted for cold runs and V1 neutral captures so V1 JSON stays identical.
    #[serde(skip_serializing_if = "Option::is_none")]
    boot_capture_input_schedule: Option<BootInputScheduleV1>,
    /// Non-legacy capture clock used by V2 boot capture; omitted for cold runs
    /// and legacy-cadence captures so their JSON stays identical.
    #[serde(skip_serializing_if = "Option::is_none")]
    boot_capture_vi_cadence: Option<BootCaptureViCadenceV2>,
    runner_sha256: String,
    rustc_compiles: bool,
    harness_runs: bool,
}

pub fn run(_args: Vec<std::ffi::OsString>) -> Result<(), crate::CommandError> {
    if let Err(error) = run_impl() {
        eprintln!("gate_rom_recompile: FAILED: {error}");
        std::process::exit(1);
    }

    Ok(())
}

fn run_impl() -> Result<(), String> {
    let rom_path = required_env_path("FN64_DISCOVER_ROM", "a .z64 ROM to recompile")
        .map_err(|error| error.to_string())?;
    let metadata =
        std::fs::metadata(&rom_path).map_err(|error| format!("reading ROM metadata: {error}"))?;
    if metadata.len() > MAX_ROM_BYTES {
        return Err(format!(
            "ROM input is {} bytes, exceeding the {MAX_ROM_BYTES}-byte limit",
            metadata.len()
        ));
    }
    let runtime_link_args = cargo_artifacts::runtime_link_args()?;
    let rom_bytes = std::fs::read(&rom_path).map_err(|error| format!("reading ROM: {error}"))?;
    let discovery_options = fn64_discover::AutoDiscoveryOptions {
        limits: fn64_discover::AutoDiscoveryLimits::default(),
        candidate_concurrency: shard_compile_jobs()?,
    };
    let detailed =
        fn64_discover::run_discovery_auto_with_options_detailed(&rom_bytes, discovery_options)
            .map_err(|error| format!("automatic discovery rejected the ROM: {error:?}"))?;
    let rom = detailed.rom;
    let boot_capture_receipt = match std::env::var("FN64_BOOT_CAPTURE_RECEIPT") {
        Ok(raw_path) => Some(load_validated_boot_capture_receipt(&raw_path, &rom)?),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err("FN64_BOOT_CAPTURE_RECEIPT is not valid UTF-8".to_owned());
        }
    };

    let prepared = prepare_rom_recompile(&rom, detailed.outcome, boot_capture_receipt.as_ref())?;
    let pack_json = prepared.pack_json_bytes()?;
    let PreparedRomRecompile {
        resident,
        composed_bank_count,
        composed,
        board,
        blocking_unsupported,
        unsupported_reasons,
        stubs,
        stub_regions,
        guarded_exits,
        guarded_exit_targets,
        whole_pack,
        materialized,
        emitted_bank_snapshot_indices,
        unreached_overlay_banks,
        physical: _,
        overlay_text: _,
        timings: _,
    } = prepared;
    let snapshots = composed.snapshots();

    let total_blocks: usize = materialized.iter().map(|bank| bank.blocks.len()).sum();
    let total_words: usize = materialized
        .iter()
        .flat_map(|bank| &bank.blocks)
        .map(|block| block.words.len())
        .sum();

    println!("=== whole-ROM CPU recompilation ===");
    println!("rom_sha256={}", rom.sha256);
    println!("internal_name={}", rom.header.name);
    println!("resident_bank={resident}");
    println!(
        "composed_banks={} emitted_banks={} unreached_overlay_banks=[{}]",
        composed_bank_count,
        materialized.len(),
        unreached_overlay_banks.join(", "),
    );
    for (&snapshot_index, bank) in emitted_bank_snapshot_indices
        .iter()
        .zip(materialized.iter())
    {
        let snapshot = &snapshots[snapshot_index];
        let bank_board = scoreboard(std::slice::from_ref(snapshot));
        let words: usize = bank.blocks.iter().map(|block| block.words.len()).sum();
        print_scoreboard(
            &format!(
                "bank={} bank_id={:#018x} pack_blocks={} pack_words={words}",
                bank.bank,
                bank.bank_id,
                bank.blocks.len(),
            ),
            &bank_board,
        );
    }
    print_scoreboard("whole_rom", &board);
    let exact = board.tally(DestinationClass::ExactAot);
    let block = board.tally(DestinationClass::BlockAot);
    println!(
        "HEADLINE unsupported={} total_recompiled_exact_plus_block_aot_bytes={}",
        blocking_unsupported,
        exact.bytes + block.bytes
    );
    println!(
        "whole-ROM BlockPack v{}: blocks={total_blocks} words={total_words} emitted_code_bytes={} portable_json_bytes={}",
        whole_pack.schema_version,
        total_words * 4,
        pack_json.len(),
    );
    println!(
        "unbacked_target_stubs impossible={} absent_device={} blocking_unsupported={blocking_unsupported}",
        stubs.no_device, stubs.absent_device
    );
    if !guarded_exits.is_empty() {
        println!(
            "guarded_unmapped_exits={} (fail-closed conditional closure; strict unconditional closure requires guarded_unmapped_exits=0)",
            guarded_exits.len()
        );
    }
    let unsupported: Vec<String> = classified_destinations(snapshots)
        .into_iter()
        .filter(|destination| destination.class() == DestinationClass::Unsupported)
        .map(|destination| {
            let mut item = format!("{:#010x}:{:?}", destination.va, destination.reason);
            if let Some(domain) = destination.reason.unmapped_hardware_domain(destination.va) {
                item.push_str(&format!("({domain:?})"));
            }
            if let Some(region) = stub_regions.get(&destination.va) {
                item.push_str(&format!("({})", region.signature()));
            } else if guarded_exit_targets.contains(&destination.va) {
                item.push_str("(stagea:guarded-unmapped-exit)");
            }
            item
        })
        .collect();
    println!("unsupported_punch_list=[{}]", unsupported.join(", "));

    let guarded_targets_vec: Vec<u32> = guarded_exit_targets.iter().copied().collect();
    let mut bank_shards = Vec::with_capacity(materialized.len());
    for (index, bank) in materialized.iter().enumerate() {
        bank_shards.push(
            plan_bank_shards_with_guarded_exits(bank, index, &guarded_targets_vec)
                .map_err(|error| format!("sharding bank {}: {error}", bank.bank))?,
        );
    }
    let runner_sha256 = runner_digest(&bank_shards);
    let harness =
        run_unless_capture_refused(boot_capture_receipt.is_some(), blocking_unsupported, || {
            compile_and_run_harness(&bank_shards, &materialized, &runtime_link_args)
        })?;
    let ran = harness.is_some();
    println!(
        "generated runners: banks={} sha256={runner_sha256} rustc_compiles={ran} harness_runs={ran}",
        materialized.len(),
    );
    if let Some(harness_report) = harness {
        for line in harness_report.lines() {
            println!("runner: {line}");
        }
        println!(
            "scope=CPU recompilation milestone: all discovered code banks emitted, digest-verified, compiled, and arbitrary-PC probed"
        );
    } else {
        println!(
            "scope=boot-capture preflight refused unsupported destinations before compilation"
        );
    }
    println!(
        "not_a_booting_game=true (RSP audio and RDP graphics are separate runtime subsystems)"
    );

    if let Ok(path) = std::env::var("FN64_RECOMPILE_REPORT") {
        let (gate_input, boot_capture_rsp_modeled_tasks) =
            report_input(boot_capture_receipt.as_ref());
        let boot_capture_input_schedule = report_input_schedule(boot_capture_receipt.as_ref());
        let boot_capture_vi_cadence = report_vi_cadence(boot_capture_receipt.as_ref());
        let report = RecompileReportV1 {
            schema: "fn64.rom-recompile-report.v1",
            schema_version: 1,
            normalized_rom_sha256: rom.sha256.clone(),
            internal_name: rom.header.name.clone(),
            banks: composed_bank_count,
            emitted_banks: materialized.len(),
            unreached_overlay_banks,
            pack_blocks: total_blocks,
            pack_words: total_words,
            emitted_code_bytes: total_words * 4,
            exact_aot_bytes: exact.bytes,
            block_aot_bytes: block.bytes,
            dynamic_mips_destinations: board.tally(DestinationClass::DynamicMips).destinations,
            unsupported_destinations: blocking_unsupported,
            unsupported_destination_reasons: unsupported_reasons,
            impossible_target_stubs: stubs.no_device,
            absent_device_target_stubs: stubs.absent_device,
            guarded_unmapped_exits: guarded_exits.len() as u64,
            total_destinations: board.total_destinations,
            gate_input,
            boot_capture_rsp_modeled_tasks,
            boot_capture_rsp_launch_policy: boot_capture_receipt
                .as_ref()
                .map(|r| r.rsp_launch_policy)
                .filter(|p| *p == RspLaunchPolicyV1::AsyncGraphicsV1),
            boot_capture_input_schedule,
            boot_capture_vi_cadence,
            runner_sha256,
            rustc_compiles: ran,
            harness_runs: ran,
        };
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&report)
                .map_err(|error| format!("serializing recompile report: {error}"))?,
        )
        .map_err(|error| format!("writing recompile report to {path}: {error}"))?;
    }

    if blocking_unsupported != 0 {
        return Err(format!(
            "{blocking_unsupported} unsupported destination(s) block a full-game gate"
        ));
    }
    Ok(())
}

// Preserve the pinned newline-separated stream without copying the entire emitted ROM.
fn runner_digest(banks: &[Vec<BankShard>]) -> String {
    let mut digest = Sha256::new();
    for (index, shard) in banks.iter().flatten().enumerate() {
        if index != 0 {
            digest.update(b"\n");
        }
        digest.update(shard.source.as_bytes());
    }
    format!("{:x}", digest.finalize())
}

fn is_zero(count: &u64) -> bool {
    *count == 0
}

fn run_unless_capture_refused(
    captured: bool,
    unsupported: u64,
    build_and_run: impl FnOnce() -> Result<String, String>,
) -> Result<Option<String>, String> {
    if captured && unsupported > 0 {
        return Ok(None);
    }
    build_and_run().map(Some)
}

struct CollectedWholeRomPack {
    whole_pack: BlockPackV1,
    emitted_bank_snapshot_indices: Vec<usize>,
    unreached_overlay_banks: Vec<String>,
}

/// Emit each composed one-bank snapshot into a single bank-name-sorted whole-ROM
/// `BlockPackV1`, keeping `emitted_bank_snapshot_indices` aligned 1-to-1 with
/// `whole_pack.banks`.
///
/// Mirrors `gate_closure::emit_block_program`: a non-`boot` overlay bank with
/// zero proven or installed blocks (e.g., a data-only overlay or an overlay
/// never reached by static closure) carries no executable code to emit, so it
/// is explicitly recorded in `unreached_overlay_banks` and skipped rather than
/// aborting the whole ROM. `BOOT_BANK` returning `NoProvenBlocks` — or any
/// non-`NoProvenBlocks` error on any bank — remains strictly fatal.
fn collect_whole_rom_block_pack(
    composed: &ValidatedComposedSnapshotsV2,
    rom: &fn64_discover::rom::NormalizedRom,
    resident_bank: &str,
    mut materialized_cache: MaterializedBackingSpanCacheV1,
) -> Result<CollectedWholeRomPack, String> {
    let snapshots = composed.snapshots();
    let mut emitted_pairs = Vec::with_capacity(snapshots.len());
    let mut unreached_overlay_banks = Vec::new();

    for (index, snapshot) in snapshots.iter().enumerate() {
        if snapshot.banks.len() != 1 {
            return Err(format!(
                "snapshot {index} contains {} banks; expected 1",
                snapshot.banks.len()
            ));
        }
        let expected_bank = &snapshot.banks[0].input.bank;
        match emit_validated_block_pack_v3_with_cache(
            composed,
            index,
            rom,
            &mut materialized_cache,
        ) {
            Ok(pack) => {
                if pack.banks.len() != 1 {
                    return Err(format!(
                        "one-bank snapshot for {expected_bank} emitted {} pack banks",
                        pack.banks.len()
                    ));
                }
                let bank = pack.banks.into_iter().next().unwrap();
                if bank.bank != *expected_bank {
                    return Err(format!(
                        "one-bank snapshot for {expected_bank} emitted mismatched bank {}",
                        bank.bank
                    ));
                }
                emitted_pairs.push((bank, index));
            }
            Err(BlockPackError::NoProvenBlocks { bank })
                if bank == *expected_bank && bank != BOOT_BANK && bank != resident_bank =>
            {
                unreached_overlay_banks.push(bank);
            }
            Err(error) => {
                return Err(format!("emitting block pack for {expected_bank}: {error:?}"));
            }
        }
    }

    emitted_pairs.sort_by(|left, right| left.0.bank.cmp(&right.0.bank));
    unreached_overlay_banks.sort();

    let (banks, emitted_bank_snapshot_indices): (Vec<_>, Vec<_>) =
        emitted_pairs.into_iter().unzip();
    if !banks.iter().any(|bank| bank.bank == resident_bank) {
        return Err(format!(
            "whole-ROM block pack is missing required resident bank {resident_bank}"
        ));
    }
    let schema_version = if banks.iter().any(|bank| {
        bank.blocks.iter().any(|block| {
            matches!(
                block.backing,
                fn64_discover::facts::BankBackingSpanV1::Materialized { .. }
            )
        })
    }) {
        BLOCK_PACK_SCHEMA_V3
    } else {
        BLOCK_PACK_SCHEMA_V2
    };

    Ok(CollectedWholeRomPack {
        whole_pack: BlockPackV1 {
            schema_version,
            normalized_rom_sha256: rom.sha256.clone(),
            banks,
        },
        emitted_bank_snapshot_indices,
        unreached_overlay_banks,
    })
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
struct PrepareStageTimings {
    overlay_recovery_secs: f64,
    overlay_recovery_reused: bool,
    composition_closure_secs: f64,
    pack_and_materialize_secs: f64,
}

struct PreparedRomRecompile {
    resident: String,
    physical: Vec<PhysicalBank>,
    overlay_text: TextExtents,
    composed_bank_count: usize,
    composed: ValidatedComposedSnapshotsV2,
    board: ClosureScoreboard,
    blocking_unsupported: u64,
    unsupported_reasons: UnsupportedDestinationReasonsSummaryV1,
    stubs: UnbackedTargetStubs,
    stub_regions: BTreeMap<u32, UnbackedFetchRegion>,
    guarded_exits: Vec<GuardedUnmappedExitV1>,
    guarded_exit_targets: BTreeSet<u32>,
    whole_pack: BlockPackV1,
    materialized: Vec<MaterializedPackedBank>,
    emitted_bank_snapshot_indices: Vec<usize>,
    unreached_overlay_banks: Vec<String>,
    timings: PrepareStageTimings,
}

impl PreparedRomRecompile {
    fn pack_json_bytes(&self) -> Result<Vec<u8>, String> {
        serde_json::to_vec(&self.whole_pack)
            .map_err(|error| format!("serializing whole-ROM BlockPack: {error}"))
    }
}

fn load_validated_boot_capture_receipt(
    raw_path: &str,
    rom: &fn64_discover::NormalizedRom,
) -> Result<BootCaptureReceiptV1, String> {
    if raw_path.trim().is_empty() {
        return Err("FN64_BOOT_CAPTURE_RECEIPT is set to an empty path".to_owned());
    }
    let json = std::fs::read_to_string(raw_path)
        .map_err(|error| format!("reading boot-capture receipt {raw_path}: {error}"))?;
    let receipt: BootCaptureReceiptV1 = serde_json::from_str(&json)
        .map_err(|error| format!("parsing boot-capture receipt {raw_path}: {error}"))?;
    validate_boot_capture_receipt(&receipt, rom)
        .map_err(|error| format!("validating boot-capture receipt {raw_path}: {error}"))?;
    Ok(receipt)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CapturePreparationScore {
    pub(super) unsupported_destinations: u64,
    pub(super) outside_all_mappings: u64,
}

pub(super) fn capture_preparation_score(
    detailed: &fn64_discover::AutoDiscoveryDetailed,
    receipt: &BootCaptureReceiptV1,
) -> Result<CapturePreparationScore, String> {
    let prepared = prepare_rom_recompile(&detailed.rom, detailed.outcome.clone(), Some(receipt))?;
    let outside_all_mappings = prepared
        .unsupported_reasons
        .by_reason
        .get("outside_all_mappings")
        .copied()
        .unwrap_or(0);
    Ok(CapturePreparationScore {
        unsupported_destinations: prepared.blocking_unsupported,
        outside_all_mappings,
    })
}

fn resolve_resident_bank_name_for_build(
    header_entry_point: u32,
    build: fn64_runtime::Ipl3Build,
    physical: &[PhysicalBank],
) -> String {
    let entry_point = build
        .checked_effective_boot_entry(header_entry_point)
        .unwrap_or(header_entry_point);
    physical
        .iter()
        .find(|bank| entry_point >= bank.va_start && entry_point < bank.va_end)
        .map(|bank| bank.bank.clone())
        .unwrap_or_else(|| physical[0].bank.clone())
}

fn resolve_resident_bank_name(
    rom: &fn64_discover::NormalizedRom,
    physical: &[PhysicalBank],
) -> String {
    resolve_resident_bank_name_for_build(
        rom.header.entry_point,
        fn64_runtime::Ipl3Build::identify(&rom.bytes),
        physical,
    )
}

fn prepare_rom_recompile(
    rom: &fn64_discover::NormalizedRom,
    outcome: fn64_discover::DiscoveryOutcome,
    boot_capture_receipt: Option<&BootCaptureReceiptV1>,
) -> Result<PreparedRomRecompile, String> {
    let mut elf = None;
    let (mut facts, overlay_recovery, boot_pi_dma_tail_overlays) = match outcome {
        fn64_discover::DiscoveryOutcome::ElfBoot { facts, elf: image } => {
            if boot_capture_receipt.is_some() {
                return Err("an IPL3 boot capture cannot authorize ELF loads".to_owned());
            }
            elf = Some(image);
            (facts, None, None)
        }
        fn64_discover::DiscoveryOutcome::RecoveredOverlays {
            facts,
            recovery,
            supplementary_pi_dma,
        } => (facts, Some(recovery), supplementary_pi_dma),
        fn64_discover::DiscoveryOutcome::BootPiDma {
            facts,
            tail_overlays,
        } => (facts, None, tail_overlays),
        other => (other.into_facts(), None, None),
    };
    let mut pi_recipes = Vec::new();
    let mut pack_cache = MaterializedBackingSpanCacheV1::default();
    let (
        admitted_capture_banks,
        capture_boot_trim_va_end,
        capture_boot_executed_max_pa,
        capture_requires_guarded_catalog,
        capture_observation,
    ): (
        Vec<BootCaptureBankV1>,
        Option<u32>,
        Option<u32>,
        bool,
        Option<BootCaptureObservationV1>,
    ) = if let Some(receipt) = boot_capture_receipt {
        validate_boot_capture_receipt(receipt, rom)
            .map_err(|error| format!("validating boot-capture receipt: {error}"))?;
        let (admission, cache) =
            admit_boot_capture_with_pi_generations_and_cache(rom, &mut facts, receipt)
                .map_err(|error| format!("admitting boot-capture receipt: {error}"))?;
        pack_cache = cache;
        pi_recipes = admission.pi_generations;
        (
            admission
                .admitted_banks
                .into_iter()
                .map(|entry| entry.bank)
                .collect(),
            admission.boot_trim_va_end,
            admission.boot_executed_max_pa,
            admission.requires_guarded_catalog,
            Some(admission.observation),
        )
    } else {
        (Vec::new(), None, None, false, None)
    };

    let mut physical = if let Some(image) = &elf {
        image
            .executable_segments()
            .map(|(bank, load)| PhysicalBank {
                bank,
                decoded: load
                    .decoded
                    .as_ref()
                    .map(|block| std::sync::Arc::<[u8]>::from(block.bytes())),
                rom_start: load.rom_start,
                rom_end: load.rom_end,
                va_start: load.va_start,
                va_end: load.va_start + (load.bytes(&rom.bytes).len() as u32 & !3),
            })
            .collect()
    } else {
        physical_banks(&facts)?
    };
    if physical.is_empty() {
        return Err("discovery proved no physical bank to recompile".to_owned());
    }

    // Compute a sound trimmed exclusive VA end for resident `boot` whenever
    // captured in-boot-shadow overlays, `boot_pi_dma` tail overlays, or
    // recovered overlays supersede `boot`'s unexecuted stale IPL3 tail.
    let mut boot_trim_va_end = capture_boot_trim_va_end;
    let mut supplementary_pi_recipes = Vec::new();
    if let Some(tail) = boot_pi_dma_tail_overlays {
        if overlay_recovery.is_some() {
            supplementary_pi_recipes.extend(tail.recipes);
        } else {
            pi_recipes.extend(tail.recipes);
        }
        boot_trim_va_end = Some(match boot_trim_va_end {
            Some(cur) => cur.min(tail.boot_trim_va_end),
            None => tail.boot_trim_va_end,
        });
    }
    if overlay_recovery.is_some() {
        if let Some(boot) = physical.iter().find(|bank| bank.bank == BOOT_BANK) {
            let boot_kseg = boot.va_start & 0xe000_0000;
            let overlay_min_start = physical
                .iter()
                .filter(|bank| {
                    bank.bank != BOOT_BANK
                        && (bank.va_start & 0xe000_0000) == boot_kseg
                        && boot.va_start < bank.va_start
                        && bank.va_start < boot.va_end
                })
                .map(|bank| bank.va_start)
                .min();
            if let Some(candidate_split) = overlay_min_start {
                if boot_trim_va_end.is_none_or(|cur| candidate_split < cur) {
                    let mut overlay_slices: Vec<OverlaySlice<'_>> = physical
                        .iter()
                        .filter(|bank| bank.bank != BOOT_BANK)
                        .filter_map(|bank| {
                            let bytes = rom
                                .bytes
                                .get(bank.rom_start as usize..bank.rom_end as usize)?;
                            Some(OverlaySlice {
                                va_start: bank.va_start,
                                bytes,
                            })
                        })
                        .collect();
                    overlay_slices.extend(admitted_capture_banks.iter().map(|bank| OverlaySlice {
                        va_start: bank.va_start,
                        bytes: bank.bytes.as_slice(),
                    }));
                    let overlay_rom_spans: Vec<(u32, u32, u32)> = physical
                        .iter()
                        .filter(|bank| bank.bank != BOOT_BANK && bank.rom_end > bank.rom_start)
                        .map(|bank| (bank.rom_start, bank.rom_end, bank.va_start))
                        .collect();
                    let boot_span = BootRomSpan {
                        rom_start: boot.rom_start,
                        rom_end: boot.rom_end,
                        va_start: boot.va_start,
                        va_end: boot.va_end,
                    };
                    if validate_static_boot_tail_trim_with_rom_spans(
                        rom,
                        &facts,
                        boot_span,
                        candidate_split,
                        &overlay_slices,
                        &overlay_rom_spans,
                        capture_boot_executed_max_pa,
                    )
                    .is_ok()
                    {
                        boot_trim_va_end = Some(candidate_split);
                    }
                }
            }
        }
    }
    if let Some(trim_end) = boot_trim_va_end {
        let mut overlay_slices: Vec<OverlaySlice<'_>> = physical
            .iter()
            .filter(|bank| bank.bank != BOOT_BANK)
            .filter_map(|bank| {
                let bytes = rom
                    .bytes
                    .get(bank.rom_start as usize..bank.rom_end as usize)?;
                Some(OverlaySlice {
                    va_start: bank.va_start,
                    bytes,
                })
            })
            .collect();
        overlay_slices.extend(admitted_capture_banks.iter().map(|bank| OverlaySlice {
            va_start: bank.va_start,
            bytes: bank.bytes.as_slice(),
        }));
        if let Some(boot) = physical.iter_mut().find(|bank| bank.bank == BOOT_BANK) {
            if boot.va_start < trim_end && trim_end < boot.va_end {
                let boot_span = BootRomSpan {
                    rom_start: boot.rom_start,
                    rom_end: boot.rom_end,
                    va_start: boot.va_start,
                    va_end: boot.va_end,
                };
                validate_resident_boot_prefix_trim_with_overwrites(
                    rom,
                    &facts,
                    boot_span,
                    trim_end,
                    capture_boot_executed_max_pa,
                    &overlay_slices,
                    &[],
                )
                .map_err(|refusal| {
                    format!(
                        "refusing to trim resident {BOOT_BANK} at 0x{trim_end:08x}: {refusal:?}"
                    )
                })?;
                let trimmed_len = trim_end - boot.va_start;
                boot.va_end = trim_end;
                boot.rom_end = boot.rom_start + trimmed_len;
            }
        }
    }
    // The resident bank is the one containing the IPL3-adjusted hardware entry
    // point (handling CIC-6103/6106 load deltas); generation topology needs it
    // named, and a generic ROM cannot assume "boot".
    let resident = if elf.is_some() {
        BOOT_BANK.to_owned()
    } else {
        resolve_resident_bank_name(rom, &physical)
    };

    let evaluated = if elf.is_none() && physical.len() == 1 && resident == BOOT_BANK {
        let mut admitted = if !admitted_capture_banks.is_empty() {
            fn64_discover::evaluated_overlay::admit_evaluated_overlays_v1(
                rom,
                &mut facts,
                physical[0].va_start,
                physical[0]
                    .bytes(rom)
                    .ok_or("boot bank outside the normalized image")?,
                &admitted_capture_banks,
            )?
        } else {
            vec![]
        };
        if admitted.is_empty() {
            let boot_span = BootRomSpan {
                rom_start: physical[0].rom_start,
                rom_end: physical[0].rom_end,
                va_start: physical[0].va_start,
                va_end: physical[0].va_end,
            };
            let rnc1 = fn64_discover::evaluated_overlay::admit_boot_rnc1_evaluated_overlays_v1(
                rom,
                &mut facts,
                boot_span,
                &admitted_capture_banks,
                capture_boot_executed_max_pa,
            )?;
            if let Some(trim_end) = rnc1.boot_trim_va_end {
                if physical[0].va_start < trim_end && trim_end < physical[0].va_end {
                    let trimmed_len = trim_end - physical[0].va_start;
                    physical[0].va_end = trim_end;
                    physical[0].rom_end = physical[0].rom_start + trimmed_len;
                }
            }
            admitted = rnc1.stages;
            if admitted.is_empty() && boot_capture_receipt.is_none() {
                let stage2 =
                    fn64_discover::evaluated_overlay::admit_boot_stage2_evaluated_overlays_v1(
                        rom,
                        &mut facts,
                        boot_span,
                        capture_boot_executed_max_pa,
                    )?;
                if let Some(trim_end) = stage2.boot_trim_va_end {
                    if physical[0].va_start < trim_end && trim_end < physical[0].va_end {
                        let trimmed_len = trim_end - physical[0].va_start;
                        physical[0].va_end = trim_end;
                        physical[0].rom_end = physical[0].rom_start + trimmed_len;
                    }
                }
                admitted = stage2.stages;
            }
        }
        admitted
    } else {
        vec![]
    };

    let captured_count = admitted_capture_banks.len();
    let total_bank_count = physical.len() + captured_count;
    let mut bank_bytes = Vec::with_capacity(total_bank_count);
    let mut bank_roots = Vec::with_capacity(total_bank_count);
    for bank in &physical {
        let bytes = bank.bytes(rom).ok_or_else(|| {
            format!(
                "{} ROM interval [{:#x},{:#x}) is outside the normalized image",
                bank.bank, bank.rom_start, bank.rom_end
            )
        })?;
        bank_bytes.push(bytes);
        bank_roots.push(callable_roots(&facts, bank));
    }

    for captured_bank in &admitted_capture_banks {
        let mut roots: BTreeSet<u32> = callable_roots_for_span(
            &facts,
            &captured_bank.bank,
            captured_bank.va_start,
            captured_bank.va_end,
        )
        .into_iter()
        .collect();
        roots.extend(captured_bank.seed_roots.iter().copied());
        bank_bytes.push(captured_bank.bytes.as_slice());
        bank_roots.push(roots.into_iter().collect());
    }

    let mut inputs = Vec::with_capacity(total_bank_count + evaluated.len());
    for (index, bank) in physical.iter().enumerate() {
        inputs.push(MaterializedBankInput {
            bank: &bank.bank,
            va_start: bank.va_start,
            bytes: bank_bytes[index],
            seed_roots: &bank_roots[index],
        });
    }
    let base = physical.len();
    for (offset, captured_bank) in admitted_capture_banks.iter().enumerate() {
        inputs.push(MaterializedBankInput {
            bank: &captured_bank.bank,
            va_start: captured_bank.va_start,
            bytes: bank_bytes[base + offset],
            seed_roots: &bank_roots[base + offset],
        });
    }

    inputs.extend(evaluated.iter().map(|stage| stage.input()));
    // Two composition paths, chosen by what discovery actually proved:
    //
    // The single-pass composer (`compose_materialized_banks_validated_v2_with_limits`)
    // trusts only `proven_function_entries`/`proven_hardware_function_entries`
    // as CFG-closure authority (see `build_cross_bank_authority_closure` in
    // `snapshot.rs`). An AKI-family physical overlay bank has no hardware entry
    // of its own, so `compose_catalog_bound_overlay_snapshots` iterates
    // composition to a fixed point over dense-AOT generations wired through a
    // generation topology and capability catalog. Captured boot banks admitted
    // via `admit_boot_capture_receipt_reconciled` carry proven
    // `EvaluatedImageReceiptV1` backing and authoritative
    // `DeterministicBootCaptureEntry` roots; they are not ROM-sourced
    // generations, so on the overlay path they compose as resident banks beside
    // the topology, which first proves no generation can write over them.
    let has_overlay_banks = physical.iter().any(|bank| bank.bank != BOOT_BANK);
    // Route generational receipts, all V2 (scripted-input or
    // non-legacy-cadence) receipts even when `superseded_banks == 0`,
    // swappable-overlay-overlapping captures
    // (`capture_requires_guarded_catalog`), AND any in-boot-shadow capture
    // (`capture_boot_trim_va_end.is_some()`) exclusively through guarded
    // catalog-bound admission (`GenerationTopologyV1` +
    // `BackedPrecompiledGenerationCatalogV1` — live SHA-256 verification +
    // write-watch), NEVER flat unguarded resident admission.
    let requires_catalog_capture = boot_capture_receipt
        .is_some_and(BootCaptureReceiptV1::requires_guarded_catalog_admission)
        || capture_requires_guarded_catalog
        || capture_boot_trim_va_end.is_some();
    let has_catalog_capture_banks =
        requires_catalog_capture && !admitted_capture_banks.is_empty();
    let compose_start = std::time::Instant::now();
    let mut overlay_evaluated = Vec::new();
    let (composed, mut overlay_text, overlay_recovery_secs, overlay_recovery_reused) =
        if let (Some(recovery), true) = (overlay_recovery.as_deref(), has_overlay_banks) {
            let (composed, text, secs, reused, admitted_bss) =
                compose_catalog_bound_overlay_snapshots(
                    rom,
                    &mut facts,
                    &physical,
                    &inputs,
                    recovery,
                    &supplementary_pi_recipes,
                    &admitted_capture_banks,
                    has_catalog_capture_banks,
                )?;
            overlay_evaluated = admitted_bss;
            (composed, text, secs, reused)
        } else if !pi_recipes.is_empty() && has_overlay_banks {
            compose_catalog_bound_boot_pi_dma_snapshots(
                rom,
                &facts,
                &physical,
                &inputs,
                &pi_recipes,
                &admitted_capture_banks,
                has_catalog_capture_banks,
            )?
        } else if has_catalog_capture_banks || !evaluated.is_empty() {
            compose_catalog_bound_generational_capture_snapshots(
                rom,
                &facts,
                &resident,
                &physical,
                &inputs,
                &admitted_capture_banks,
                &evaluated,
            )?
        } else {
            let composed = compose_materialized_banks_validated_v2_with_limits(
                rom,
                &facts,
                &inputs,
                MultiBankCompositionLimits::default(),
            )
            .map_err(|error| format!("composing snapshot banks: {error}"))?;
            (composed, TextExtents::new(), 0.0, false)
        };
    inputs.extend(overlay_evaluated.iter().map(|stage| stage.input()));
    let composition_closure_secs =
        (compose_start.elapsed().as_secs_f64() - overlay_recovery_secs).max(0.0);
    let board = scoreboard(composed.snapshots());
    let audit = unsupported_destination_audit_v1(composed.snapshots());
    let bank_views: Vec<BankCodeView<'_>> = inputs
        .iter()
        .map(|input| BankCodeView {
            bank: input.bank,
            va_start: input.va_start,
            bytes: input.bytes,
            is_resident_boot: input.bank == resident && input.bank == BOOT_BANK,
        })
        .collect();
    let guarded_exits = guarded_unmapped_exits_v1(
        composed.snapshots(),
        &audit,
        &bank_views,
        capture_observation.as_ref(),
    );
    let guarded_exit_targets: BTreeSet<u32> = guarded_exits
        .iter()
        .map(|exit| exit.destination_va)
        .collect();
    let unsupported_reasons = summarize_blocking_unsupported(&audit, &guarded_exit_targets);
    let stubs = unbacked_target_stubs(&audit);
    let stub_regions: BTreeMap<u32, UnbackedFetchRegion> = audit
        .iter()
        .filter_map(|d| Some((d.destination_va, d.trap_stub_region()?)))
        .collect();
    let deducted = stubs.total() + guarded_exits.len() as u64;
    let blocking_unsupported = board.unsupported.checked_sub(deducted).ok_or_else(|| {
        format!(
            "{} unbacked-target stubs + {} guarded unmapped exits exceed {} unsupported destinations",
            stubs.total(),
            guarded_exits.len(),
            board.unsupported
        )
    })?;

    let pack_start = std::time::Instant::now();
    let CollectedWholeRomPack {
        whole_pack,
        emitted_bank_snapshot_indices,
        unreached_overlay_banks,
    } = collect_whole_rom_block_pack(&composed, rom, &resident, pack_cache)?;
    let materialized = materialize_block_pack_with_facts(&whole_pack, rom, Some(&facts))
        .map_err(|error| format!("materializing whole-ROM BlockPack: {error}"))?;
    let pack_and_materialize_secs = pack_start.elapsed().as_secs_f64();

    let composed_bank_count = inputs.len();
    // Register admitted evaluated overlays (e.g. cold boot stage-2, RNC1,
    // self-materialized `.bss`) in `physical` and `overlay_text` so native
    // overlay planning (`--overlays native`) resolves their bytes and `.text`
    // bounds identically to ROM-backed overlays.
    for stage in evaluated.iter().chain(overlay_evaluated.iter()) {
        let stage_input = stage.input();
        let stage_len = u32::try_from(stage_input.bytes.len())
            .map_err(|_| format!("evaluated bank {} exceeds u32 length", stage.bank()))?;
        let va_end = stage
            .start()
            .checked_add(stage_len)
            .ok_or_else(|| format!("evaluated bank {} VA span overflow", stage.bank()))?;
        if !physical.iter().any(|existing| existing.bank == stage.bank()) {
            physical.push(PhysicalBank {
                decoded: Some(std::sync::Arc::<[u8]>::from(stage_input.bytes)),
                bank: stage.bank().to_owned(),
                rom_start: 0,
                rom_end: 0,
                va_start: stage.start(),
                va_end,
            });
        }
        overlay_text
            .entry(stage.bank().to_owned())
            .or_insert(stage.start()..stage.text_end());
    }
    Ok(PreparedRomRecompile {
        resident,
        physical,
        overlay_text,
        composed_bank_count,
        composed,
        board,
        blocking_unsupported,
        unsupported_reasons,
        stubs,
        stub_regions,
        guarded_exits,
        guarded_exit_targets,
        whole_pack,
        materialized,
        emitted_bank_snapshot_indices,
        unreached_overlay_banks,
        timings: PrepareStageTimings {
            overlay_recovery_secs,
            overlay_recovery_reused,
            composition_closure_secs,
            pack_and_materialize_secs,
        },
    })
}

fn print_scoreboard(label: &str, board: &ClosureScoreboard) {
    println!("{label}");
    for class in DestinationClass::ALL {
        let tally = board.tally(class);
        println!(
            "  {:<12} destinations={} bytes={}",
            class.label(),
            tally.destinations,
            tally.bytes
        );
    }
    println!("  total_destinations={}", board.total_destinations);
}

/// Compose an AKI-family overlay ROM (`DiscoveryOutcome::RecoveredOverlays`)
/// through the catalog-bound direct-transfer fixed point, so cross-bank
/// authority (a proven call from the boot bank landing at an overlay's load
/// address) can reach each overlay's blocks. See the call site in `run()` for
/// why the single-pass composer cannot do this at all.
///
/// Consumes the winning [`OverlayRecovery`] carried directly inside
/// [`fn64_discover::DiscoveryOutcome::RecoveredOverlays`], eliminating duplicate
/// ROM scans, re-normalization, and strategy/recovery mismatches by type.
fn compose_catalog_bound_generational_capture_snapshots(
    rom: &fn64_discover::NormalizedRom,
    facts: &FactDb,
    resident_name: &str,
    physical: &[PhysicalBank],
    inputs: &[MaterializedBankInput<'_>],
    captured_banks: &[BootCaptureBankV1],
    evaluated: &[fn64_discover::evaluated_overlay::EvaluatedOverlayV1],
) -> Result<(ValidatedComposedSnapshotsV2, TextExtents, f64, bool), String> {
    let resident = physical
        .iter()
        .find(|bank| bank.bank == resident_name)
        .ok_or_else(|| {
            format!("generational boot-capture composition requires resident bank {resident_name:?}")
        })?;
    let dense_inputs = [DenseAotGenerationInput {
        name: resident.bank.as_str(),
        source_rom_start: resident.rom_start,
        source_rom_end: resident.rom_end,
        load_start: resident.va_start,
        text_start: resident.va_start,
        text_end: resident.va_end,
        data_start: resident.va_end,
        data_end: resident.va_end,
        bss_start: resident.va_end,
        bss_end: resident.va_end,
    }];
    let dense_pack = build_dense_aot_pack_v1(rom, &dense_inputs)
        .map_err(|error| format!("building dense AOT pack for generational capture: {error:?}"))?;
    let topology =
        fn64_discover::generation_topology::build_generation_topology_with_evaluated_overlays_v1(
            rom,
            &dense_pack,
            resident_name,
            ROM_RECOMPILE_RESIDENT_TAIL_IDENTITY_DOMAIN_V1,
            &[],
            captured_banks,
            evaluated,
        )
        .map_err(|error| format!("building generational boot-capture topology: {error}"))?;
    for bank in physical.iter().filter(|bank| bank.bank != resident_name) {
        if let Some(conflict) = topology.resident_span_conflict_v1(bank.va_start, bank.va_end) {
            return Err(format!(
                "static resident bank {:?} [{:#010x}, {:#010x}) conflicts with generational boot-capture topology: {conflict:?}",
                bank.bank, bank.va_start, bank.va_end
            ));
        }
    }
    let generation_catalog = build_backed_dense_generation_catalog_with_boot_captures_v1(
        rom,
        &dense_pack,
        &topology,
        captured_banks,
    )
    .map_err(|error| format!("building generational boot-capture runtime catalog: {error}"))?;
    let catalog_fixed_point =
        compose_catalog_bound_direct_transfer_fixed_point_with_boot_captures_v1(
            rom,
            facts,
            inputs,
            &dense_pack,
            &topology,
            &generation_catalog,
            captured_banks,
            CatalogTransferFixedPointLimitsV1::default(),
        )
        .map_err(|error| {
            format!("composing catalog-bound generational boot-capture transfer closure: {error:?}")
        })?;
    Ok((catalog_fixed_point.into_validated(), TextExtents::new(), 0.0, false))
}

fn compose_catalog_bound_boot_pi_dma_snapshots(
    rom: &fn64_discover::NormalizedRom,
    facts: &FactDb,
    physical: &[PhysicalBank],
    inputs: &[MaterializedBankInput<'_>],
    recipes: &[(String, OverlayLoadRecipeV1)],
    captured_banks: &[BootCaptureBankV1],
    use_guarded_catalog_for_captures: bool,
) -> Result<(ValidatedComposedSnapshotsV2, TextExtents, f64, bool), String> {
    let overlay_banks: Vec<&PhysicalBank> = physical
        .iter()
        .filter(|bank| bank.bank != BOOT_BANK)
        .collect();
    let resident = physical
        .iter()
        .find(|bank| bank.bank == BOOT_BANK)
        .ok_or_else(|| "boot_pi_dma overlay composition requires a resident boot bank".to_string())?;
    let mut dense_inputs = vec![DenseAotGenerationInput {
        name: BOOT_BANK,
        source_rom_start: resident.rom_start,
        source_rom_end: resident.rom_end,
        load_start: resident.va_start,
        text_start: resident.va_start,
        text_end: resident.va_end,
        data_start: resident.va_end,
        data_end: resident.va_end,
        bss_start: resident.va_end,
        bss_end: resident.va_end,
    }];
    let mut matched_recipes = Vec::with_capacity(overlay_banks.len());
    for bank in &overlay_banks {
        let (_, recipe) = recipes
            .iter()
            .find(|(name, recipe)| {
                name == &bank.bank
                    && recipe.rom_start == bank.rom_start
                    && recipe.rom_end == bank.rom_end
            })
            .ok_or_else(|| {
                format!(
                    "{} ROM interval [{:#x},{:#x}) has no matching boot_pi_dma overlay recipe",
                    bank.bank, bank.rom_start, bank.rom_end
                )
            })?;
        dense_inputs.push(DenseAotGenerationInput::from((bank.bank.as_str(), recipe)));
        matched_recipes.push(recipe.clone());
    }
    let mut use_guarded_catalog_for_captures = use_guarded_catalog_for_captures;
    if !captured_banks.is_empty()
        && !use_guarded_catalog_for_captures
        && captured_banks.iter().any(|captured| {
            admitted_overlay_span_conflict_v1(&matched_recipes, captured.va_start, captured.va_end)
                .is_some()
        })
    {
        use_guarded_catalog_for_captures = true;
    }
    let dense_pack = build_dense_aot_pack_v1(rom, &dense_inputs)
        .map_err(|error| format!("building dense AOT pack for boot_pi_dma overlays: {error:?}"))?;
    let catalog_fixed_point = if use_guarded_catalog_for_captures {
        let topology = build_generation_topology_with_boot_captures_v1(
            rom,
            &dense_pack,
            BOOT_BANK,
            ROM_RECOMPILE_RESIDENT_TAIL_IDENTITY_DOMAIN_V1,
            &matched_recipes,
            captured_banks,
        )
        .map_err(|error| format!("building boot_pi_dma generation topology: {error}"))?;
        let generation_catalog = build_backed_dense_generation_catalog_with_boot_captures_v1(
            rom,
            &dense_pack,
            &topology,
            captured_banks,
        )
        .map_err(|error| format!("building boot_pi_dma runtime generation catalog: {error}"))?;
        compose_catalog_bound_direct_transfer_fixed_point_with_boot_captures_v1(
            rom,
            facts,
            inputs,
            &dense_pack,
            &topology,
            &generation_catalog,
            captured_banks,
            CatalogTransferFixedPointLimitsV1::default(),
        )
        .map_err(|error| {
            format!("composing catalog-bound boot_pi_dma transfer closure: {error:?}")
        })?
    } else {
        let topology = build_generation_topology_v1(
            rom,
            &dense_pack,
            BOOT_BANK,
            ROM_RECOMPILE_RESIDENT_TAIL_IDENTITY_DOMAIN_V1,
            &matched_recipes,
        )
        .map_err(|error| format!("building boot_pi_dma generation topology: {error}"))?;
        for captured in captured_banks {
            if let Some(conflict) =
                topology.resident_span_conflict_v1(captured.va_start, captured.va_end)
            {
                return Err(resident_capture_conflict(captured, conflict));
            }
        }
        let generation_catalog =
            build_backed_dense_generation_catalog_v1(rom, &dense_pack, &topology)
                .map_err(|error| format!("building boot_pi_dma runtime generation catalog: {error}"))?;
        compose_catalog_bound_direct_transfer_fixed_point_v1(
            rom,
            facts,
            inputs,
            &dense_pack,
            &topology,
            &generation_catalog,
            CatalogTransferFixedPointLimitsV1::default(),
        )
        .map_err(|error| {
            format!("composing catalog-bound boot_pi_dma transfer closure: {error:?}")
        })?
    };
    Ok((
        catalog_fixed_point.into_validated(),
        TextExtents::new(),
        0.0,
        false,
    ))
}

fn compose_catalog_bound_overlay_snapshots(
    rom: &fn64_discover::NormalizedRom,
    facts: &mut FactDb,
    physical: &[PhysicalBank],
    inputs: &[MaterializedBankInput<'_>],
    recovery: &OverlayRecovery,
    supplementary_pi_recipes: &[(String, OverlayLoadRecipeV1)],
    captured_banks: &[BootCaptureBankV1],
    mut use_guarded_catalog_for_captures: bool,
) -> Result<
    (
        ValidatedComposedSnapshotsV2,
        TextExtents,
        f64,
        bool,
        Vec<fn64_discover::evaluated_overlay::EvaluatedOverlayV1>,
    ),
    String,
> {
    let overlay_recovery_secs = 0.0;
    let overlay_recovery_reused = true;
    let overlay_banks: Vec<&PhysicalBank> = physical
        .iter()
        .filter(|bank| bank.bank != BOOT_BANK)
        .collect();
    let supplementary_by_bank: BTreeMap<&str, &OverlayLoadRecipeV1> = supplementary_pi_recipes
        .iter()
        .map(|(name, recipe)| (name.as_str(), recipe))
        .collect();
    let recovered_overlay_banks: Vec<&PhysicalBank> = overlay_banks
        .iter()
        .copied()
        .filter(|bank| !supplementary_by_bank.contains_key(bank.bank.as_str()))
        .collect();
    let composed_intervals: BTreeSet<(u32, u32)> = recovered_overlay_banks
        .iter()
        .map(|bank| (bank.rom_start, bank.rom_end))
        .collect();
    let GateOverlayRecipes { recipes, source } = if recovered_overlay_banks.is_empty() {
        GateOverlayRecipes {
            recipes: Vec::new(),
            source: GateOverlayRecipeSource::LoadOnlyFallback,
        }
    } else {
        recover_gate_overlay_recipes(&rom.bytes, &recovery, &recovered_overlay_banks)?
    };
    if !captured_banks.is_empty() && !use_guarded_catalog_for_captures {
        // Promote captured banks into guarded catalog composition whenever
        // load-only overlay arenas are unbounded or a captured bank conflicts
        // with an admitted overlay arena. Downstream
        // `build_generation_topology_with_boot_captures_v1` enforces resident
        // `boot` physical immutability (`ResidentAliasConflict`) and
        // `BackedPrecompiledGenerationCatalogV1` guards every activation with
        // live SHA-256 verification and write-watch invalidation.
        let supplementary_list: Vec<OverlayLoadRecipeV1> = supplementary_pi_recipes
            .iter()
            .map(|(_, recipe)| recipe.clone())
            .collect();
        let overlaps_supplementary = !supplementary_list.is_empty()
            && captured_banks.iter().any(|captured| {
                admitted_overlay_span_conflict_v1(
                    &supplementary_list,
                    captured.va_start,
                    captured.va_end,
                )
                .is_some()
            });
        let needs_guarded_promotion = overlaps_supplementary
            || match source {
                GateOverlayRecipeSource::AdmittedSectionRecipes => {
                    captured_banks.iter().any(|captured| {
                        admitted_overlay_span_conflict_v1(
                            &recipes,
                            captured.va_start,
                            captured.va_end,
                        )
                        .is_some()
                    })
                }
                GateOverlayRecipeSource::LoadOnlyFallback => {
                    match admitted_load_only_arenas(&rom.bytes, &recovery) {
                        AdmittedOverlayArenas::Unbounded => true,
                        AdmittedOverlayArenas::Bounded(bounded) => {
                            captured_banks.iter().any(|captured| {
                                admitted_overlay_span_conflict_v1(
                                    &bounded,
                                    captured.va_start,
                                    captured.va_end,
                                )
                                .is_some()
                            })
                        }
                    }
                }
            };
        if needs_guarded_promotion {
            use_guarded_catalog_for_captures = true;
        }
    }

    let resident = physical
        .iter()
        .find(|bank| bank.bank == BOOT_BANK)
        .ok_or_else(|| "recovered-overlay composition requires a resident boot bank".to_string())?;
    // The boot bank's whole physical extent is trusted as one flat text
    // region (no data/bss split), matching what this gate's single-bank path
    // already assumed for every non-overlay ROM -- the IPL3 boot copy is a
    // fixed-size, fixed-offset physical span (`BOOT_COPY_ROM_START`/`SIZE` in
    // `banks.rs`), never a table-described load image with its own text/data
    // boundary the way an overlay recipe is.
    let mut dense_inputs = vec![DenseAotGenerationInput {
        name: BOOT_BANK,
        source_rom_start: resident.rom_start,
        source_rom_end: resident.rom_end,
        load_start: resident.va_start,
        text_start: resident.va_start,
        text_end: resident.va_end,
        data_start: resident.va_end,
        data_end: resident.va_end,
        bss_start: resident.va_end,
        bss_end: resident.va_end,
    }];

    // Match each overlay `PhysicalBank` to its recipe by ROM source interval,
    // not by list position: `physical_banks` derives its order from
    // `proven_rom_mappings()` (bank-name sorted), while `admitted_overlay_
    // load_recipes_v1` preserves the admitted table's own raw record order,
    // which `scan_recovered_overlay_regions` deduplicates/renames through a
    // `BTreeMap` keyed by `(rom_start, rom_end)` -- a different sort key than
    // bank name. The two orders coincide whenever bank names sort the same
    // way their source intervals do, but nothing proves they always must;
    // matching by the ROM interval both sides actually share is exact
    // regardless, and a bank with no matching recipe fails loudly instead of
    // silently pairing with the wrong overlay's text/data/bss split.
    //
    // A descriptor record can be admitted by the overlay search and still not
    // become a proven bank: `scan_recovered_overlay_regions` leaves a record
    // Open when delta_vote never resolved it, and an Open bank is not
    // composed. One corpus ROM has exactly one such record among seven.
    //
    // Those recipes describe overlays this composition does not contain, so
    // they are dropped rather than counted. Dropping is safe in the direction
    // that matters -- every remaining recipe still has to pair with a bank by
    // exact ROM interval below, so a recipe cannot silently stand in for a
    // different overlay. The reverse (a bank with no recipe) stays fatal.
    let recipes: Vec<OverlayLoadRecipeV1> = recipes
        .into_iter()
        .filter(|recipe| composed_intervals.contains(&(recipe.rom_start, recipe.rom_end)))
        .collect();
    if recovered_overlay_banks.len() != recipes.len() {
        return Err(format!(
            "recovered {} overlay bank(s) but {} admitted load recipe(s)",
            recovered_overlay_banks.len(),
            recipes.len()
        ));
    }
    // `build_generation_topology_v1` below zips its own `dense_pack.generations`
    // (built from `dense_inputs`, in `overlay_banks` order) against whatever
    // recipe slice it is given, POSITIONALLY (`overlays.iter().zip(recipes)` in
    // `generation_topology.rs`) -- so the recipe list passed to it must already
    // be reordered into that same order, not the admitted table's raw record
    // order `recipes` started in. `matched_recipes` carries that reordering
    // alongside `dense_inputs` so the two stay in lockstep by construction.
    let mut matched_recipes = Vec::with_capacity(overlay_banks.len());
    let mut text = TextExtents::new();
    for bank in &overlay_banks {
        if let Some(&sup_recipe) = supplementary_by_bank.get(bank.bank.as_str()) {
            if sup_recipe.rom_start != bank.rom_start
                || sup_recipe.rom_end != bank.rom_end
                || sup_recipe.load_start != bank.va_start
            {
                return Err(format!(
                    "supplementary boot_pi_dma bank {} does not match its recipe",
                    bank.bank
                ));
            }
            dense_inputs.push(DenseAotGenerationInput::from((
                bank.bank.as_str(),
                sup_recipe,
            )));
            matched_recipes.push(sup_recipe.clone());
            continue;
        }
        let recipe = recipes
            .iter()
            .find(|recipe| recipe.rom_start == bank.rom_start && recipe.rom_end == bank.rom_end)
            .ok_or_else(|| {
                format!(
                    "{} ROM interval [{:#x},{:#x}) has no matching admitted overlay recipe",
                    bank.bank, bank.rom_start, bank.rom_end
                )
            })?;
        dense_inputs.push(DenseAotGenerationInput::from((bank.bank.as_str(), recipe)));
        if source == GateOverlayRecipeSource::AdmittedSectionRecipes {
            text.insert(bank.bank.clone(), recipe.text_start..recipe.text_end);
        }
        matched_recipes.push(recipe.clone());
    }

    let evaluated_bss = if source == GateOverlayRecipeSource::AdmittedSectionRecipes {
        let overlay_recipe_pairs: Vec<(&str, &OverlayLoadRecipeV1)> = overlay_banks
            .iter()
            .zip(matched_recipes.iter())
            .map(|(bank, recipe)| (bank.bank.as_str(), recipe))
            .collect();
        fn64_discover::evaluated_overlay::admit_overlay_bss_self_materialized_overlays_v1(
            rom,
            facts,
            &overlay_recipe_pairs,
        )?
    } else {
        Vec::new()
    };
    let mut all_inputs: Vec<MaterializedBankInput<'_>> = inputs
        .iter()
        .map(|input| MaterializedBankInput {
            bank: input.bank,
            va_start: input.va_start,
            bytes: input.bytes,
            seed_roots: input.seed_roots,
        })
        .collect();
    all_inputs.extend(evaluated_bss.iter().map(|stage| stage.input()));

    let dense_pack = build_dense_aot_pack_v1(rom, &dense_inputs)
        .map_err(|error| format!("building dense AOT pack: {error:?}"))?;
    // The identity domain is a content-hashing salt, not game-specific logic
    // (see `build_generation_topology_v1`'s own doc comment); it only needs
    // to be a fixed distinguishing tag for this gate's own resident-tail
    // generation identity, the same role `gate_wm2000_recompile`'s WM-specific
    // constant plays for its one hardcoded game.
    let catalog_fixed_point = if use_guarded_catalog_for_captures {
        let topology =
            fn64_discover::generation_topology::build_generation_topology_with_evaluated_overlays_v1(
                rom,
                &dense_pack,
                BOOT_BANK,
                ROM_RECOMPILE_RESIDENT_TAIL_IDENTITY_DOMAIN_V1,
                &matched_recipes,
                captured_banks,
                &evaluated_bss,
            )
            .map_err(|error| format!("building generation topology: {error}"))?;
        let generation_catalog = build_backed_dense_generation_catalog_with_boot_captures_v1(
            rom,
            &dense_pack,
            &topology,
            captured_banks,
        )
        .map_err(|error| format!("building runtime generation catalog: {error}"))?;
        compose_catalog_bound_direct_transfer_fixed_point_with_boot_captures_v1(
            rom,
            facts,
            &all_inputs,
            &dense_pack,
            &topology,
            &generation_catalog,
            captured_banks,
            CatalogTransferFixedPointLimitsV1::default(),
        )
        .map_err(|error| format!("composing catalog-bound overlay transfer closure: {error:?}"))?
    } else {
        let topology =
            fn64_discover::generation_topology::build_generation_topology_with_evaluated_overlays_v1(
                rom,
                &dense_pack,
                BOOT_BANK,
                ROM_RECOMPILE_RESIDENT_TAIL_IDENTITY_DOMAIN_V1,
                &matched_recipes,
                &[],
                &evaluated_bss,
            )
            .map_err(|error| format!("building generation topology: {error}"))?;
        for captured in captured_banks {
            if let Some(conflict) =
                topology.resident_span_conflict_v1(captured.va_start, captured.va_end)
            {
                return Err(resident_capture_conflict(captured, conflict));
            }
        }
        let generation_catalog =
            build_backed_dense_generation_catalog_v1(rom, &dense_pack, &topology)
                .map_err(|error| format!("building runtime generation catalog: {error}"))?;
        compose_catalog_bound_direct_transfer_fixed_point_v1(
            rom,
            facts,
            &all_inputs,
            &dense_pack,
            &topology,
            &generation_catalog,
            CatalogTransferFixedPointLimitsV1::default(),
        )
        .map_err(|error| format!("composing catalog-bound overlay transfer closure: {error:?}"))?
    };
    Ok((
        catalog_fixed_point.into_validated(),
        text,
        overlay_recovery_secs,
        overlay_recovery_reused,
        evaluated_bss,
    ))
}

fn resident_capture_conflict(
    captured: &BootCaptureBankV1,
    conflict: ResidentSpanConflictV1<'_>,
) -> String {
    let detail = match conflict {
        ResidentSpanConflictV1::NotDirectMapped => "is not a direct-mapped span".to_owned(),
        ResidentSpanConflictV1::AliasesGeneration(generation) => format!(
            "aliases generation {:?} invalidation arena [{:#010x}, {:#010x})",
            generation.name, generation.invalidation_start, generation.invalidation_end
        ),
        ResidentSpanConflictV1::AliasesAdmittedOverlay(recipe) => format!(
            "aliases admitted overlay ROM [{:#x}, {:#x}) load arena [{:#010x}, {:#010x})",
            recipe.rom_start, recipe.rom_end, recipe.load_start, recipe.bss_end
        ),
    };
    format!(
        "captured bank {:?} [{:#010x}, {:#010x}) {detail}; a resident boot capture cannot occupy a swappable overlay slot",
        captured.bank, captured.va_start, captured.va_end
    )
}

/// Load arenas of every overlay the descriptor table admits, including those
/// discovery never composed. A load-only table is bounded with the same
/// per-slot union or shared arena the composed overlays' recipes use.
#[derive(Debug, PartialEq, Eq)]
enum AdmittedOverlayArenas {
    Bounded(Vec<OverlayLoadRecipeV1>),
    Unbounded,
}

/// Whether `recipes` are every admitted section recipe or load-only recipes
/// synthesized for the composed overlays alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GateOverlayRecipeSource {
    AdmittedSectionRecipes,
    LoadOnlyFallback,
}

#[derive(Debug)]
struct GateOverlayRecipes {
    recipes: Vec<OverlayLoadRecipeV1>,
    source: GateOverlayRecipeSource,
}

fn admitted_load_only_arenas(
    normalized_rom_bytes: &[u8],
    recovery: &OverlayRecovery,
) -> AdmittedOverlayArenas {
    // A record delta_vote linked somewhere other than its descriptor
    // destination may load at either address; no single arena bounds it.
    let contradicted = recovery
        .admissions
        .iter()
        .filter(|admission| admission.admitted)
        .any(|admission| {
            admission.region_deltas.len() != admission.table.records.len()
                || admission
                    .table
                    .records
                    .iter()
                    .zip(&admission.region_deltas)
                    .any(|(record, delta)| {
                        delta.is_some_and(|(delta, va_start)| {
                            va_start != record.vram_dest
                                || record.rom_start.wrapping_add(delta) != va_start
                        })
                    })
        });
    if contradicted {
        return AdmittedOverlayArenas::Unbounded;
    }
    let synthesize = |mappings: Vec<OverlayLoadMappingV1>| {
        synthesize_flat_text_recipes(&mappings)
            .or_else(|| synthesize_flat_text_recipes_for_arenas(&mappings))
    };
    let every_admitted_record: Vec<(u32, u32, u32)> = recovery
        .admissions
        .iter()
        .filter(|admission| admission.admitted)
        .flat_map(|admission| &admission.table.records)
        .map(|record| (record.rom_start, record.rom_end, record.vram_dest))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    admitted_overlay_load_mappings_v1(normalized_rom_bytes, recovery)
        .ok()
        .and_then(synthesize)
        .or_else(|| {
            proven_overlay_load_mappings_v1(normalized_rom_bytes, recovery, &every_admitted_record)
                .ok()
                .and_then(synthesize)
        })
        .map_or(AdmittedOverlayArenas::Unbounded, AdmittedOverlayArenas::Bounded)
}

/// Recover overlay load recipes from normalized big-endian ROM bytes for
/// `compose_catalog_bound_overlay_snapshots`.
///
/// Recipes with complete section/BSS extents are always preferred. When
/// `admitted_overlay_load_recipes_v1` fails with
/// `NoUniqueAdmittedTable { admitted: 2.., refusal }`, at least one admitted
/// table parsed as complete nine-word section recipes and `refusal` names why
/// the tables could not be combined; that error is fatal so
/// declared mutable data and BSS bounds are never silently discarded into flat
/// text. Only when no admitted table carries valid section recipes does this
/// fall back to load-only mappings (table-wide first, then proven-bank
/// connected arenas).
fn recover_gate_overlay_recipes(
    normalized_rom_bytes: &[u8],
    recovery: &OverlayRecovery,
    overlay_banks: &[&PhysicalBank],
) -> Result<GateOverlayRecipes, String> {
    let composed_intervals: BTreeSet<(u32, u32)> = overlay_banks
        .iter()
        .map(|bank| (bank.rom_start, bank.rom_end))
        .collect();
    let proven_overlay_specs: Vec<(u32, u32, u32)> = overlay_banks
        .iter()
        .map(|bank| (bank.rom_start, bank.rom_end, bank.va_start))
        .collect();

    match admitted_overlay_load_recipes_v1(normalized_rom_bytes, recovery) {
        Ok(recipes) => Ok(GateOverlayRecipes {
            recipes,
            source: GateOverlayRecipeSource::AdmittedSectionRecipes,
        }),
        Err(error @ OverlayRecipeError::NoUniqueAdmittedTable { admitted: 2.., .. }) => Err(format!(
            "recovering complete overlay load recipes: {error:?}"
        )),
        Err(recipe_error) => {
            let strict_fallback = admitted_overlay_load_mappings_v1(normalized_rom_bytes, recovery)
                .ok()
                .and_then(|mappings| {
                    let composed: Vec<OverlayLoadMappingV1> = mappings
                        .into_iter()
                        .filter(|mapping| {
                            composed_intervals.contains(&(mapping.rom_start, mapping.rom_end))
                        })
                        .collect();
                    (composed.len() == overlay_banks.len())
                        .then(|| synthesize_flat_text_recipes(&composed))
                        .flatten()
                });
            if let Some(recipes) = strict_fallback {
                Ok(GateOverlayRecipes {
                    recipes,
                    source: GateOverlayRecipeSource::LoadOnlyFallback,
                })
            } else {
                let mappings = proven_overlay_load_mappings_v1(
                    normalized_rom_bytes,
                    recovery,
                    &proven_overlay_specs,
                )
                .map_err(|mapping_error| {
                    format!(
                        "recovering complete overlay load recipes: {recipe_error:?}; \
                         load-only fallback also failed: {mapping_error:?}"
                    )
                })?;
                synthesize_flat_text_recipes_for_arenas(&mappings)
                    .map(|recipes| GateOverlayRecipes {
                        recipes,
                        source: GateOverlayRecipeSource::LoadOnlyFallback,
                    })
                    .ok_or_else(|| {
                        format!(
                            "recovering complete overlay load recipes: {recipe_error:?}; \
                             load-only fallback proved no valid invalidation arena"
                        )
                    })
            }
        }
    }
}

/// Turn load-only mappings into recipes the composition path can consume,
/// treating each overlay as flat text with no data/bss split.
///
/// This is the same shape the resident boot bank already uses on every ROM
/// this gate admits: `text = [load_start, load_end)`, with data and bss empty
/// at the end. The boot copy is a fixed physical span with no table-described
/// section boundary, and a load-only overlay is in exactly that position --
/// its descriptor proves an image and a destination and says nothing about
/// sections.
///
/// The one thing flat text cannot supply honestly is `bss_end`, which
/// `generation_topology` uses as the invalidation high-water mark. A
/// per-overlay image end is only a lower bound on what that overlay touches,
/// so using it would risk leaving stale bytes after a swap. Every recipe here
/// therefore carries the SHARED-SLOT UNION as its `bss_end`: these overlays all
/// load to one address, so the union is the region any activation can occupy,
/// and invalidating it is conservative for each overlay individually. That is
/// why this returns `None` unless `shared_slot_invalidation_range` proves a
/// single slot -- without one, no sound union exists and refusing is correct.
///
/// What this still cannot rule out is bss beyond the union, which a load-only
/// descriptor by definition does not record. The union covers every byte any
/// overlay's own descriptor accounts for; an overlay that zeroes memory past
/// its declared allocation would escape it. Recipes are preferred wherever a
/// ROM supplies them precisely because their nine-role layout closes that gap.
fn synthesize_flat_text_recipes(
    mappings: &[OverlayLoadMappingV1],
) -> Option<Vec<OverlayLoadRecipeV1>> {
    // One range per destination slot. A table may hold several independent
    // slots (Cruis'n USA: two overlays sharing one, a third alone), so each
    // overlay takes the union of ITS OWN slot -- not a union across slots,
    // which would over-invalidate live memory belonging to an overlay that
    // was never swapped.
    let slot_ranges = per_slot_invalidation_ranges(mappings)?;
    mappings
        .iter()
        .map(|mapping| {
            let image = mapping.loaded_range()?;
            let invalidation_end = slot_ranges
                .iter()
                .find(|range| range.start == image.start)?
                .end;
            Some(OverlayLoadRecipeV1 {
                schema: OVERLAY_RECIPE_SCHEMA_V1.to_string(),
                descriptor_rom_offset: mapping.descriptor_rom_offset,
                rom_start: mapping.rom_start,
                rom_end: mapping.rom_end,
                load_start: image.start,
                text_start: image.start,
                text_end: image.end,
                data_start: image.end,
                data_end: image.end,
                bss_start: image.end,
                // This slot's union, not this overlay's own end: see above.
                bss_end: invalidation_end,
                loaded_sha256: mapping.loaded_sha256.clone(),
                // This synthesized recipe has no section split -- text spans
                // the whole image (text_end == image.end above) -- so the text
                // digest is the loaded digest by construction.
                text_sha256: mapping.loaded_sha256.clone(),
            })
        })
        .collect()
}

/// Variant of [`synthesize_flat_text_recipes`] for proven overlays whose
/// load ranges form overlapping hierarchical arenas (e.g., a base mode overlay
/// whose tail hosts smaller sub-overlays, or a larger sibling spanning both).
///
/// Each overlay receives the exclusive end of its connected arena as
/// `bss_end`, so activating it conservatively invalidates every byte from its
/// `load_start` to the end of the arena without affecting disjoint arenas.
fn synthesize_flat_text_recipes_for_arenas(
    mappings: &[OverlayLoadMappingV1],
) -> Option<Vec<OverlayLoadRecipeV1>> {
    let arenas = arena_invalidation_ranges(mappings)?;
    mappings
        .iter()
        .map(|mapping| {
            let image = mapping.loaded_range()?;
            let reach_end = mapping.proven_reach_end()?;
            let invalidation_end = arenas
                .iter()
                .find(|arena| arena.start <= image.start && reach_end <= arena.end)?
                .end;
            Some(OverlayLoadRecipeV1 {
                schema: OVERLAY_RECIPE_SCHEMA_V1.to_string(),
                descriptor_rom_offset: mapping.descriptor_rom_offset,
                rom_start: mapping.rom_start,
                rom_end: mapping.rom_end,
                load_start: image.start,
                text_start: image.start,
                text_end: image.end,
                data_start: image.end,
                data_end: image.end,
                bss_start: image.end,
                bss_end: invalidation_end,
                loaded_sha256: mapping.loaded_sha256.clone(),
                text_sha256: mapping.loaded_sha256.clone(),
            })
        })
        .collect()
}

fn physical_banks(facts: &FactDb) -> Result<Vec<PhysicalBank>, String> {
    let mut banks = Vec::new();
    for fact in facts.proven_rom_mappings() {
        let Fact::RomMapping {
            bank,
            rom_space,
            rom_start,
            rom_end,
            va_start,
            va_end,
        } = fact
        else {
            unreachable!("proven_rom_mappings returned a non-mapping fact")
        };
        if *rom_space != RomAddressSpace::Physical {
            continue;
        }
        if rom_end.checked_sub(*rom_start) != va_end.checked_sub(*va_start) {
            return Err(format!(
                "physical bank {bank} has unequal ROM and VA extents"
            ));
        }
        banks.push(PhysicalBank {
            decoded: None,
            bank: bank.clone(),
            rom_start: *rom_start,
            rom_end: *rom_end,
            va_start: *va_start,
            va_end: *va_end,
        });
    }
    banks.sort_by(|left, right| left.bank.cmp(&right.bank));
    Ok(banks)
}

fn callable_roots(facts: &FactDb, bank: &PhysicalBank) -> Vec<u32> {
    callable_roots_for_span(facts, &bank.bank, bank.va_start, bank.va_end)
}

fn callable_roots_for_span(
    facts: &FactDb,
    bank_name: &str,
    va_start: u32,
    va_end: u32,
) -> Vec<u32> {
    let mut roots: BTreeSet<u32> = facts
        .proven_function_entries(bank_name)
        .into_iter()
        .collect();
    for fact in facts.facts() {
        let Fact::FunctionEntryClaim {
            target,
            evidence,
            proposed_state,
            ..
        } = fact
        else {
            continue;
        };
        if target.bank != bank_name
            || target.pc < va_start
            || target.pc >= va_end
            || !matches!(
                proposed_state,
                ProofState::Candidate | ProofState::Supported | ProofState::Proven
            )
            || !matches!(
                evidence,
                FunctionEntryEvidence::DirectJal { .. }
                    | FunctionEntryEvidence::ResolvedJalr { .. }
                    | FunctionEntryEvidence::ExhaustiveIndirectCall { .. }
                    | FunctionEntryEvidence::TableEntry { .. }
                    | FunctionEntryEvidence::HandlerTablePointer { .. }
            )
        {
            continue;
        }
        roots.insert(target.pc);
    }
    roots.into_iter().collect()
}

/// One 8 KiB-bounded slice of one bank's materialized words, already
/// rendered to Rust source by the dense shard emitter.
///
/// This is the actual fix for the compile-time cliff: emission itself is
/// split before any function is generated, so no single emitted `fn` -- and
/// therefore no single `rustc` pass -- ever sees more than
/// [`MAX_SHARD_WORDS`] words, regardless of how large the source bank is.
#[derive(Clone)]
struct BankShard {
    /// Index into `materialized`/`bank_shards` identifying the owning bank.
    bank_index: usize,
    /// This shard's ordinal within its bank, used to name its function.
    shard_index: usize,
    /// `[start_va, end_va)`: the guest PC range this shard's own generated
    /// `match pc {}` arms cover. Used by the bank's dispatcher wrapper to
    /// route a PC to the shard that owns it.
    start_va: u32,
    end_va: u32,
    /// Rust adapter in the driver when the unit is a C object.
    c_wrapper: Option<String>,
    source: String,
}

impl BankShard {
    fn fn_name(&self) -> String {
        format!(
            "run_rom_bank_{}_shard_{}",
            self.bank_index, self.shard_index
        )
    }
}

/// Split one materialized bank into dense shard runners, each covering at
/// most [`MAX_SHARD_WORDS`] words of one block.
///
/// A block is split at shard boundaries, never across blocks -- blocks may
/// have gaps between them (proven code spans are not required to be
/// contiguous), and a gap PC must remain unmapped, not silently absorbed
/// into an adjacent block's shard. Splitting *inside* a block reuses the
/// exact idiom `dense_aot_pack.rs` already uses for contiguous ROM/RDRAM
/// shards: `delay_lookahead` is the word immediately following this slice
/// within the same block, so a control transfer that is a shard's last
/// owned word still gets its correct architectural delay-slot word; the
/// true last word of a block that dangles mid control-transfer pair (no
/// admitted successor in the block at all) is a malformed proven span the
/// dense emitter is right to reject loudly, since executing it would fault
/// identically under the sparse emitter too.
///
/// `artifact_vram_start/end` is set to the *whole bank's* extent (its first
/// block's start through its last block's end), not this shard's own
/// narrower range. That is what keeps every in-bank control transfer --
/// including ones that land in a different shard of the same bank -- typed
/// as `BlockExit::Transfer(same BankId, target)` rather than
/// `ResolveTransfer` (see `emit.rs` `ExecutionDomain::contains`): the
/// generated dispatcher wrapper below is what actually owns routing that
/// `Transfer` to the shard function whose range contains `target`, so no
/// resolver or per-shard `BankId` is needed to stitch shards of one bank
/// back together.
///
/// `verify_live_words: false`: this gate is a compile-and-probe
/// certification run against a freshly allocated, mostly-zeroed probe
/// `Rdram`, not a live-RDRAM boot (see `emit.rs:79-82` -- "compile-only
/// generic emitter probes may leave code out of guest memory"). The probe
/// harness never loads bank words into its `Rdram`, so live-word
/// verification would spuriously fault on every probed instruction.
#[cfg(test)]
fn plan_bank_shards(
    bank: &MaterializedPackedBank,
    bank_index: usize,
) -> Result<Vec<BankShard>, String> {
    plan_bank_shards_with_guarded_exits(bank, bank_index, &[])
}

fn plan_bank_shards_with_guarded_exits(
    bank: &MaterializedPackedBank,
    bank_index: usize,
    guarded_unmapped_targets: &[u32],
) -> Result<Vec<BankShard>, String> {
    emit_bank_shards_with_guarded_exits(
        bank,
        bank_index,
        MAX_SHARD_WORDS,
        ExecutionImage::Probe,
        guarded_unmapped_targets,
    )
}

/// [`plan_bank_shards`] with an explicit word bound.
///
/// The bound is a parameter so the within-block split path can be exercised
/// without a ROM whose blocks exceed [`MAX_SHARD_WORDS`]. Every corpus ROM
/// measured so far has blocks far smaller than the production bound, so the
/// split loop's second iteration would otherwise never run under test.
#[cfg(test)]
fn plan_bank_shards_with_bound(
    bank: &MaterializedPackedBank,
    bank_index: usize,
    max_shard_words: usize,
) -> Result<Vec<BankShard>, String> {
    emit_bank_shards(bank, bank_index, max_shard_words, ExecutionImage::Probe)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExecutionImage {
    Probe,
    Live,
}

impl ExecutionImage {
    /// The probe harness runs shards with no host catalog. The live image
    /// runs on the shared reel boot, which installs host bindings the emitter
    /// cannot see.
    fn link_calls(self) -> LinkCallLowering<'static> {
        match self {
            Self::Probe => LinkCallLowering::Pinned(&[]),
            Self::Live => LinkCallLowering::RuntimeResolved,
        }
    }
}

#[cfg(test)]
fn emit_bank_shards(
    bank: &MaterializedPackedBank,
    bank_index: usize,
    max_shard_words: usize,
    image: ExecutionImage,
) -> Result<Vec<BankShard>, String> {
    emit_bank_shards_with_guarded_exits(bank, bank_index, max_shard_words, image, &[])
}

fn emit_bank_shards_with_guarded_exits(
    bank: &MaterializedPackedBank,
    bank_index: usize,
    max_shard_words: usize,
    image: ExecutionImage,
    guarded_unmapped_targets: &[u32],
) -> Result<Vec<BankShard>, String> {
    assert!(
        max_shard_words > 0,
        "shard bound must admit at least one word"
    );
    let bank_id = BankId::new(bank.bank_id);
    let artifact_start = bank
        .blocks
        .first()
        .map(|block| block.start_va)
        .ok_or_else(|| "bank has no blocks to shard".to_string())?;
    let artifact_end = bank
        .blocks
        .last()
        .map(|block| {
            block
                .start_va
                .checked_add(
                    u32::try_from(block.words.len())
                        .expect("block word count exceeds u32")
                        .checked_mul(4)
                        .expect("block byte length exceeds u32"),
                )
                .expect("block virtual extent exceeds u32")
        })
        .expect("bank blocks non-empty, checked above");

    // A block whose final word is a control transfer has its architectural
    // delay slot in the NEXT block when the two are adjacent. `block_pack`
    // normally folds that word into the block, but only when no other block
    // already owns it; where one does, the severed pair survives into here
    // and the emitter refuses with MissingArchitecturalDelayWord. Indexing
    // each block's first word by its `start_va` lets the last shard of an
    // adjacent predecessor borrow the successor's first word as its lookahead.
    let next_block_first_word: BTreeMap<u32, u32> = bank
        .blocks
        .iter()
        .filter_map(|block| Some((block.start_va, *block.words.first()?)))
        .collect();

    let mut shards = Vec::new();
    for block in &bank.blocks {
        let mut offset = 0usize;
        while offset < block.words.len() {
            let shard_len = max_shard_words.min(block.words.len() - offset);
            let shard_words = &block.words[offset..offset + shard_len];
            let shard_start = block
                .start_va
                .checked_add(u32::try_from(offset).unwrap() * 4)
                .expect("shard start exceeds u32");
            // Within a block the lookahead is simply the next word. At a
            // block end it is the adjacent block's first word, and only when
            // the two are contiguous -- a gap between blocks is not an
            // architectural successor, so a non-adjacent block never lends
            // its word.
            let delay_lookahead = block.words.get(offset + shard_len).copied().or_else(|| {
                let shard_end =
                    shard_start.checked_add(u32::try_from(shard_len).ok()?.checked_mul(4)?)?;
                next_block_first_word.get(&shard_end).copied()
            });
            let preceding_word_has_delay_slot = offset
                .checked_sub(1)
                .and_then(|prev| block.words.get(prev).copied())
                .is_some_and(|word| fn64_cpu_runtime::decode(word).has_delay_slot());
            let shard_index = shards.len();
            let name = format!("run_rom_bank_{bank_index}_shard_{shard_index}");
            let input = &DenseBankShardInput {
                name: &name,
                bank: bank_id,
                image_vram_start: artifact_start,
                image_vram_end: artifact_end,
                artifact_vram_start: artifact_start,
                artifact_vram_end: artifact_end,
                shard_vram_start: shard_start,
                words: shard_words,
                delay_lookahead,
                verify_live_words: image == ExecutionImage::Live,
            };
            let source = emit_dense_bank_shard_runner_function_with_guarded_exits(
                input,
                preceding_word_has_delay_slot,
                image.link_calls(),
                guarded_unmapped_targets,
            )
            .map_err(|error| {
                format!(
                    "bank {} shard {shard_index} at {shard_start:#010X}: {error:?}",
                    bank.bank
                )
            })?;
            shards.push(BankShard {
                bank_index,
                shard_index,
                start_va: shard_start,
                end_va: shard_start + shard_len as u32 * 4,
                c_wrapper: None,
                source,
            });
            offset += shard_len;
        }
    }
    Ok(shards)
}

/// One bounded compile unit: a contiguous run of shards (in `bank_shards`
/// flattened order) whose combined emitted-code word count does not exceed
/// [`MAX_COMPILE_UNIT_WORDS`]. Since every shard is already bounded by
/// [`MAX_SHARD_WORDS`] (half of [`MAX_COMPILE_UNIT_WORDS`]), a unit holds
/// one or more whole shards -- never a fraction of a shard, and no single
/// shard is ever itself oversized relative to the unit bound the way a whole
/// unsharded bank used to be.
struct CompileUnit {
    /// Indices into the flattened shard list, in ascending order.
    shard_indices: Vec<usize>,
}

/// Partition shards into compile units by accumulated word count, in
/// deterministic flattened order. Grouping is geometry-derived (word counts
/// from the already-planned shards, iterated in the caller's fixed order) so
/// two runs on the same ROM produce identical unit boundaries.
fn plan_compile_units(shards: &[BankShard]) -> Vec<CompileUnit> {
    plan_compile_units_split(shards, usize::MAX)
}

/// [`plan_compile_units`] starting a fresh compile unit at the first shard
/// whose `bank_index >= split_bank_index`, so adding unproven banks never
/// changes the unit boundaries or cached rlibs of earlier proven banks.
/// Maximum emitted-code words per Rust compile unit for live field/shell AOT
/// builds (`field_probe`). Finer units than Stage A's [`MAX_COMPILE_UNIT_WORDS`]
/// keep multi-core CPUs saturated on medium ROMs and slash tail-wave latency on
/// large ROMs without inflating link overhead.
const FIELD_COMPILE_UNIT_WORDS: usize = 1_024;
/// Maximum Rust shards grouped into one live field/shell compile unit so ROMs
/// with many tiny non-contiguous blocks do not skew hundreds of functions onto
/// one `rustc` worker.
const MAX_FIELD_UNIT_SHARDS: usize = 64;

/// [`plan_compile_units`] starting a fresh compile unit at the first shard
/// whose `bank_index >= split_bank_index`, so adding unproven banks never
/// changes the unit boundaries or cached rlibs of earlier proven banks.
fn plan_compile_units_split(shards: &[BankShard], split_bank_index: usize) -> Vec<CompileUnit> {
    plan_compile_units_with_limits(
        shards,
        split_bank_index,
        MAX_COMPILE_UNIT_WORDS,
        usize::MAX,
    )
}

/// Live field/shell compile-unit planner using [`FIELD_COMPILE_UNIT_WORDS`] and
/// [`MAX_FIELD_UNIT_SHARDS`] for Rust shards while preserving the unproven-bank
/// cache-boundary split and C backend's 96-function cap.
fn plan_compile_units_for_field(shards: &[BankShard], split_bank_index: usize) -> Vec<CompileUnit> {
    plan_compile_units_with_limits(
        shards,
        split_bank_index,
        FIELD_COMPILE_UNIT_WORDS,
        MAX_FIELD_UNIT_SHARDS,
    )
}

fn plan_compile_units_with_limits(
    shards: &[BankShard],
    split_bank_index: usize,
    max_rust_words: usize,
    max_rust_shards: usize,
) -> Vec<CompileUnit> {
    let mut units = Vec::new();
    let mut current = Vec::new();
    let mut current_words = 0usize;
    let mut in_unproven = false;
    for (index, shard) in shards.iter().enumerate() {
        let shard_words = ((shard.end_va - shard.start_va) / 4) as usize;
        let crosses_split = !in_unproven && shard.bank_index >= split_bank_index;
        if crosses_split {
            in_unproven = true;
        }
        let changes_language =
            index > 0 && shards[index - 1].c_wrapper.is_some() != shard.c_wrapper.is_some();
        let is_c = shard.c_wrapper.is_some();
        let word_limit = if is_c {
            MAX_COMPILE_UNIT_WORDS
        } else {
            max_rust_words
        };
        // Tiny resident blocks otherwise put hundreds of functions on
        // one worker while the other cores finish early.
        let many_functions = if is_c {
            current.len() >= 96
        } else {
            current.len() >= max_rust_shards
        };
        if !current.is_empty()
            && (crosses_split
                || many_functions
                || changes_language
                || current_words + shard_words > word_limit)
        {
            units.push(CompileUnit {
                shard_indices: std::mem::take(&mut current),
            });
            current_words = 0;
        }
        current.push(index);
        current_words += shard_words;
    }
    if !current.is_empty() {
        units.push(CompileUnit {
            shard_indices: current,
        });
    }
    units
}

/// Shared prelude every generated `.rs` file (shard or driver) opens with.
// `CpuException` is required here even though the unsharded gate's identical
// prelude omitted it: that omission was a latent bug masked by never being
// exercised end-to-end before (see task-1-report.md). The sparse emitter
// writes bare `CpuException::Variant` paths for trap/break/cop-unusable
// exception exits, so any compile unit containing such a block needs the
// import.
const GENERATED_PRELUDE: &str = "#![allow(clippy::all, unused)]\nuse fn64_cpu_runtime::{BankId, BlockExit, BlockProgram, BlockRun, CodeBank, CodeSpan, CpuException, CpuFault, CpuFaultKind, ExecutionKey, GeneratedBankRunner, GuestPc, InstructionBudget, ProgramError, Rdram, RecompContext};\n\n";

/// Rust units share the driver prelude. C units define their own scalar ABI.
fn render_shard_source(unit: &CompileUnit, shards: &[BankShard]) -> String {
    let mut source = if shards[unit.shard_indices[0]].c_wrapper.is_some() {
        String::new()
    } else {
        String::from(GENERATED_PRELUDE)
    };
    for &index in &unit.shard_indices {
        source.push_str(&shards[index].source);
        source.push('\n');
    }
    source
}

/// Shared per-bank span tables, constructors and dispatchers. Each dispatcher
/// routes a PC to its owning shard through the compile unit's `--extern` name.
///
/// The wrapper is what makes shard splitting transparent to `BlockProgram`:
/// `BlockProgram::register` allows exactly one runner function per `BankId`
/// (a second `register` on the same id is `ProgramError::DuplicateBank`), so
/// a bank's several shard functions cannot each be registered directly.
/// Every in-bank control transfer the shard emitter produces targets the
/// same real `BankId` (because `plan_bank_shards` sets each shard's
/// `artifact_vram_start/end` to the whole bank's extent), so it always
/// re-enters through `BlockProgram::run`, which looks the wrapper up by
/// that one `BankId` and re-dispatches by range -- no `ResolveTransfer` or
/// per-shard synthetic `BankId` is needed for shards of the *same* bank.
fn render_bank_dispatchers(
    image: ExecutionImage,
    units: &[CompileUnit],
    shards: &[BankShard],
    banks: &[MaterializedPackedBank],
) -> String {
    let mut source = String::from(GENERATED_PRELUDE);
    source.push_str("type ShardRunner = fn(ExecutionKey, InstructionBudget, &mut RecompContext, &mut Rdram) -> BlockRun;\n\n");

    // Map each flattened shard index to the compile unit (crate) that holds
    // it, so the wrapper can call `shard_{unit}::run_rom_bank_{b}_shard_{s}`.
    let mut unit_of_shard = vec![0usize; shards.len()];
    for (unit_index, unit) in units.iter().enumerate() {
        for &index in &unit.shard_indices {
            unit_of_shard[index] = unit_index;
        }
        if shards[unit.shard_indices[0]].c_wrapper.is_some() {
            writeln!(source, "mod shard_{unit_index} {{ use super::*;").unwrap();
            for &index in &unit.shard_indices {
                source.push_str(shards[index].c_wrapper.as_deref().expect("C unit"));
            }
            source.push_str("}\n");
        }
    }

    for (bank_index, bank) in banks.iter().enumerate() {
        let mut bank_shards: Vec<(usize, &BankShard)> = shards
            .iter()
            .enumerate()
            .filter(|(_, shard)| shard.bank_index == bank_index)
            .collect();
        bank_shards.sort_by_key(|(_, shard)| shard.start_va);
        assert!(
            bank_shards
                .windows(2)
                .all(|pair| pair[0].1.end_va <= pair[1].1.start_va),
            "bank {} shards must be strictly non-overlapping for binary search",
            bank.bank
        );

        // One flat word slice + plain `(start_va, word_offset, word_len)` tuples
        // per bank: emitting `&[(u32, &[u32])]` forced LLVM to materialize tens
        // of thousands of anonymous `&[u32]` globals and pointer relocations on
        // block-heavy ROMs.
        writeln!(source, "const WORDS_{bank_index}: &[u32] = &[")
            .expect("writing generated bank word table header");
        for block in &bank.blocks {
            for chunk in block.words.chunks(16) {
                source.push_str("   ");
                for &word in chunk {
                    write!(source, " {word:#010X},").expect("writing generated bank word");
                }
                source.push('\n');
            }
        }
        writeln!(source, "];\n").expect("writing generated bank word table footer");

        writeln!(source, "const SPANS_{bank_index}: &[(u32, u32, u32)] = &[")
            .expect("writing generated span table");
        let mut word_offset = 0u32;
        for block in &bank.blocks {
            let word_len = u32::try_from(block.words.len()).expect("block word count exceeds u32");
            writeln!(
                source,
                "    ({:#010X}, {word_offset}, {word_len}),",
                block.start_va
            )
            .expect("writing generated span");
            word_offset = word_offset
                .checked_add(word_len)
                .expect("bank word offset exceeds u32");
        }
        let turns = match image {
            ExecutionImage::Live => ".with_dynamic_turns()",
            ExecutionImage::Probe => "",
        };
        writeln!(
            source,
            "];\n\npub fn code_bank_{bank_index}() -> CodeBank {{\n    let id = BankId::new({:#018X});\n    let spans = SPANS_{bank_index}.iter().map(|&(va, word_offset, word_len)| {{\n        let start = word_offset as usize;\n        let end = start + word_len as usize;\n        CodeSpan::new(id, GuestPc::new(va), WORDS_{bank_index}[start..end].to_vec()).unwrap()\n    }}).collect();\n    CodeBank::from_spans(id, spans).unwrap(){turns}\n}}\n",
            bank.bank_id
        )
        .expect("writing generated CodeBank constructor");

        // Dispatcher table + binary search: O(log N) lookup and O(1) LLVM CFG
        // size regardless of block count (a linear `if` chain over 20,000+
        // shards hits an LLVM `-O` compile-time cliff on titles like NDYE).
        // `bank_shards` is sorted by ascending non-overlapping `[start_va,
        // end_va)`, so a PC in a gap between blocks returns `Err` and faults
        // with `UnmappedPc`, matching the single-function emitter's `_ =>` arm.
        let c_bank =
            !bank_shards.is_empty() && bank_shards.iter().all(|(_, s)| s.c_wrapper.is_some());
        let runner = if c_bank {
            "&fn64_cpu_runtime::c_turn::Shard<'static>"
        } else {
            "ShardRunner"
        };
        let borrow = if c_bank { "&" } else { "" };
        writeln!(
            source,
            "const SHARDS_{bank_index}: &[(u32, u32, {runner})] = &["
        )
        .expect("writing generated shard dispatch table header");
        for &(flat_index, shard) in &bank_shards {
            let unit_index = unit_of_shard[flat_index];
            writeln!(
                source,
                "    ({:#010X}, {:#010X}, {borrow}shard_{unit_index}::{}),",
                shard.start_va,
                shard.end_va,
                shard.fn_name(),
            )
            .expect("writing generated shard dispatch table entry");
        }
        writeln!(source, "];\n").expect("writing generated shard dispatch table footer");

        let bank_start = bank.blocks.first().map(|block| block.start_va).unwrap_or(0);
        let bank_end = bank
            .blocks
            .last()
            .map(|block| block.start_va + block.words.len() as u32 * 4)
            .unwrap_or(0);
        writeln!(
            source,
            "#[inline(never)]\n#[allow(unused_variables, unused_mut)]\npub fn run_rom_bank_{bank_index}(entry: ExecutionKey, budget: InstructionBudget, ctx: &mut RecompContext, mem: &mut Rdram) -> BlockRun {{"
        )
        .expect("writing generated dispatcher wrapper header");
        if c_bank {
            // C banks use a compact direct index for dense geometry with
            // cross-shard chaining inside `local_range`. Sparse C banks retain
            // binary-search lookup with the same cross-shard chaining.
            let mut emitted_indexed = false;
            if bank_shards.len() < u16::MAX as usize {
                let start = bank_shards.first().unwrap().1.start_va;
                let len = ((bank_shards.last().unwrap().1.end_va - start) / 4) as usize;
                if len <= 1 << 18 {
                    let mut index = vec![0u16; len];
                    for (i, (_, shard)) in bank_shards.iter().enumerate() {
                        let lo = ((shard.start_va - start) / 4) as usize;
                        let hi = ((shard.end_va - start) / 4) as usize;
                        index[lo..hi].fill(i as u16 + 1);
                    }
                    writeln!(
                        source,
                        "    static INDEX: &[u16] = &{index:?};\n    fn64_cpu_runtime::c_turn::run_bank_indexed(SHARDS_{bank_index}, INDEX, {start}, {bank_start:#010X}, {bank_end:#010X}, entry, budget, ctx, mem)"
                    )
                    .unwrap();
                    emitted_indexed = true;
                }
            }
            if !emitted_indexed {
                writeln!(
                    source,
                    "    fn64_cpu_runtime::c_turn::run_bank_binary(SHARDS_{bank_index}, {bank_start:#010X}, {bank_end:#010X}, entry, budget, ctx, mem)"
                )
                .unwrap();
            }
            writeln!(source, "}}\n").expect("writing generated dispatcher wrapper footer");
        } else {
            writeln!(source, "    let pc = entry.pc.get();")
                .expect("writing generated dispatcher wrapper body");
            writeln!(
                source,
                "    if let Ok(index) = SHARDS_{bank_index}.binary_search_by(|&(start, end, _)| {{\n        if pc < start {{\n            std::cmp::Ordering::Greater\n        }} else if pc >= end {{\n            std::cmp::Ordering::Less\n        }} else {{\n            std::cmp::Ordering::Equal\n        }}\n    }}) {{\n        return (SHARDS_{bank_index}[index].2)(entry, budget, ctx, mem);\n    }}"
            )
            .expect("writing generated dispatcher wrapper binary search");
            writeln!(
                source,
                "    BlockRun::new(BlockExit::Fault(CpuFault {{ at: entry, kind: CpuFaultKind::UnmappedPc {{ bank_start: {bank_start:#010X}, bank_end: {bank_end:#010X} }} }}), 0)"
            )
            .expect("writing generated dispatcher wrapper fallback");
            writeln!(source, "}}\n").expect("writing generated dispatcher wrapper footer");
        }

        writeln!(
            source,
            "pub fn register_run_rom_bank_{bank_index}(program: &mut BlockProgram, code: CodeBank) -> Result<(), ProgramError> {{\n    program.register(code, GeneratedBankRunner::new(BankId::new({:#018X}), run_rom_bank_{bank_index}))\n}}\n",
            bank.bank_id
        )
        .expect("writing generated registration helper");
    }

    source
}

fn render_driver_source(
    units: &[CompileUnit],
    shards: &[BankShard],
    banks: &[MaterializedPackedBank],
) -> String {
    let mut source = render_bank_dispatchers(ExecutionImage::Probe, units, shards, banks);
    source.push_str(
        "fn probe(program: &BlockProgram, bank: BankId, pc: u32) -> BlockRun {\n    let mut storage = vec![0u8; 8 * 1024 * 1024];\n    let mut mem = Rdram::new(&mut storage);\n    let mut ctx = RecompContext::new();\n    // A fresh context zeroes every TLB entry, which makes all 32 share\n    // entry_hi = 0 and therefore match any address -- the VR4300 calls that\n    // undefined, and the runtime correctly traps it. Give each entry a\n    // distinct VPN so an arbitrary-PC probe faults on the guest code's own\n    // behavior instead of on unconfigured probe state.\n    ctx.initialize_invalid_tlb_entries();\n    ctx.set_r(29, 0x8070_0000);\n    let mut key = ExecutionKey::new(bank, GuestPc::new(pc));\n    let mut remaining = 4096u32;\n    let mut total_instructions = 0u32;\n    loop {\n        let budget = InstructionBudget::new(remaining).unwrap();\n        let run = program.run(key, budget, &mut ctx, &mut mem);\n        total_instructions += run.instructions;\n        remaining = remaining.saturating_sub(run.instructions);\n        // Artificial shard splits return same-bank `BlockExit::Transfer`; keep\n        // stepping until the 4,096-instruction budget is exhausted or a real\n        // exit (host/external transfer, fault, or checkpoint) is reached.\n        match run.exit {\n            BlockExit::Transfer(next) if next.bank == bank && run.instructions > 0 => {\n                if remaining == 0 {\n                    return BlockRun::new(BlockExit::Checkpoint(next), total_instructions);\n                }\n                key = next;\n            }\n            exit => return BlockRun::new(exit, total_instructions),\n        }\n    }\n}\n\nfn main() {\n    let mut program = BlockProgram::new();\n",
    );
    for bank_index in 0..banks.len() {
        writeln!(
            source,
            "    register_run_rom_bank_{bank_index}(&mut program, code_bank_{bank_index}()).unwrap();"
        )
        .expect("writing generated registration");
    }
    for bank in banks {
        let Some(first) = bank.blocks.first() else {
            continue;
        };
        let middle = &bank.blocks[bank.blocks.len() / 2];
        for (kind, pc) in [("first", first.start_va), ("middle", middle.start_va)] {
            writeln!(
                source,
                "    let run = probe(&program, BankId::new({:#018X}), {pc:#010X});\n    assert!(run.instructions > 0 || matches!(run.exit, BlockExit::Fault(_)));\n    println!(\"bank={} bank_id={:#018x} {kind}_pc={pc:#010x} instructions={{}} exit={{:?}}\", run.instructions, run.exit);",
                bank.bank_id,
                bank.bank,
                bank.bank_id
            )
            .expect("writing generated arbitrary-PC probe");
        }
        // An unaligned PC must produce the typed architectural fault, never a
        // silent miss: the emitter's own soundness check. `BlockProgram::run`
        // rejects an unaligned entry through `CodeCatalog::resolve` before any
        // generated runner (wrapper or not) is ever called, and that path
        // produces the architecturally precise `CpuFaultKind::Exception {
        // exception: AddressErrorLoad, .. }` (see
        // `CpuFault::instruction_address_error`'s doc comment: `UnalignedPc`
        // is reserved for the separate interpreter-fallback compatibility
        // path, which this gate never exercises). `BlockProgram::run` reports
        // this as one attempted-fetch instruction, not zero (see
        // `attempted_fetch = u32::from(matches!(fault.kind,
        // CpuFaultKind::Exception { .. }))` in `execution.rs`). Sharding did
        // not change this path or its output; the previous assertion had
        // simply never been exercised end-to-end before (see
        // task-1-report.md for two other bugs of this exact kind).
        writeln!(
            source,
            "    let unaligned = probe(&program, BankId::new({:#018X}), {:#010X});\n    assert!(matches!(unaligned.exit, BlockExit::Fault(CpuFault {{ kind: CpuFaultKind::Exception {{ exception: CpuException::AddressErrorLoad, .. }}, .. }})));\n    assert_eq!(unaligned.instructions, 1);\n    println!(\"bank={} unaligned_pc={:#010x} typed_fault=AddressErrorLoad\");",
            bank.bank_id,
            first.start_va | 1,
            bank.bank,
            first.start_va | 1,
        )
        .expect("writing generated unaligned probe");
    }
    source.push_str("}\n");
    source
}

const RLIB_CACHE_DIR_NAME: &str = "r1";
const RLIB_CACHE_KEY_DOMAIN: &[u8] = b"fn64-rom-recompile-rlib-cache-v1\0";
/// 24 hex chars (96 bits) of the SHA-256 shard key keeps Windows MSVC `link.exe`
/// paths well below `MAX_PATH` (260 chars). The full 64-hex key is still stored
/// and verified in the `.rlib.sha256` sidecar on every cache hit.
const SHARD_KEY_PREFIX_LEN: usize = 24;
const SHARD_STAGING_PREFIX: &str = ".s";

fn shard_crate_name(key: &str) -> String {
    assert!(
        key.len() >= SHARD_KEY_PREFIX_LEN,
        "shard cache key must be at least {SHARD_KEY_PREFIX_LEN} hex chars"
    );
    format!("fn64_s_{}", &key[..SHARD_KEY_PREFIX_LEN])
}

fn shard_rlib_filename(key: &str) -> String {
    format!("lib{}.rlib", shard_crate_name(key))
}

static TEMP_DIR_NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn default_rlib_cache_dir() -> PathBuf {
    std::env::temp_dir().join(RLIB_CACHE_DIR_NAME)
}

// Generated sources and archives can contain guest code even when the host
// uses a shared temporary directory and a permissive umask.
fn create_private_dir(path: &Path, recursive: bool) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(recursive).create(path)
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn create(parent: &Path, prefix: &str) -> Result<Self, String> {
        let pid = std::process::id();
        loop {
            let nonce = TEMP_DIR_NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let candidate = parent.join(format!("{prefix}-{pid}-{nonce}"));
            match create_private_dir(&candidate, false) {
                Ok(()) => return Ok(Self(candidate)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(format!(
                        "creating temporary directory {}: {error}",
                        candidate.display()
                    ));
                }
            }
        }
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CacheDisposition {
    Hit,
    Miss,
}

struct ShardCacheContext {
    cache_dir: PathBuf,
    rustc_vv: Vec<u8>,
    runtime_rlib_fingerprints: Vec<(String, [u8; 32])>,
    extra_link_flags: Vec<Vec<u8>>,
}

impl ShardCacheContext {
    fn new(cache_dir: PathBuf, runtime_link_args: &[std::ffi::OsString]) -> Result<Self, String> {
        create_private_dir(&cache_dir, true).map_err(|error| {
            format!(
                "creating shard rlib cache directory {}: {error}",
                cache_dir.display()
            )
        })?;
        let rustc_vv_out = Command::new(rustc_program())
            .arg("-vV")
            .env("RUSTUP_AUTO_INSTALL", "0")
            .output()
            .map_err(|error| format!("invoking `rustc -vV`: {error}"))?;
        if !rustc_vv_out.status.success() {
            return Err(format!(
                "`rustc -vV` exited {}: {}",
                rustc_vv_out.status,
                String::from_utf8_lossy(&rustc_vv_out.stderr).trim()
            ));
        }

        let mut runtime_rlib_fingerprints = Vec::new();
        let mut extra_link_flags = Vec::new();
        let mut index = 0usize;
        while index < runtime_link_args.len() {
            let arg = &runtime_link_args[index];
            if arg == "--extern" {
                let spec = runtime_link_args
                    .get(index + 1)
                    .ok_or_else(|| "trailing `--extern` in runtime_link_args".to_owned())?;
                runtime_rlib_fingerprints.push(fingerprint_extern_rlib(spec)?);
                index += 2;
            } else if let Some(spec) = strip_os_prefix(arg, "--extern=") {
                runtime_rlib_fingerprints.push(fingerprint_extern_rlib(&spec)?);
                index += 1;
            } else if arg == "-L" {
                // `-L dependency=<dir>` paths vary across Cargo target/worktree
                // layouts; transitive crate compatibility is already bound by
                // hashing the direct `--extern` `.rlib` bytes (whose `.rmeta`
                // encodes upstream SVHs).
                if index + 1 >= runtime_link_args.len() {
                    return Err("trailing `-L` in runtime_link_args".to_owned());
                }
                index += 2;
            } else if strip_os_prefix(arg, "-L").is_some() {
                index += 1;
            } else {
                extra_link_flags.push(arg.as_encoded_bytes().to_vec());
                index += 1;
            }
        }

        Ok(Self {
            cache_dir,
            rustc_vv: rustc_vv_out.stdout,
            runtime_rlib_fingerprints,
            extra_link_flags,
        })
    }

    fn cache_key(&self, compile_flags: &[&str], shard_source: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(fn64_runtime::TimingRevision::PLAY.cache_suffix());
        hasher.update(RLIB_CACHE_KEY_DOMAIN);
        update_len_prefixed(&mut hasher, &self.rustc_vv);

        hasher.update((self.runtime_rlib_fingerprints.len() as u64).to_le_bytes());
        for (crate_name, digest) in &self.runtime_rlib_fingerprints {
            update_len_prefixed(&mut hasher, crate_name.as_bytes());
            hasher.update(digest);
        }

        hasher.update((self.extra_link_flags.len() as u64).to_le_bytes());
        for flag in &self.extra_link_flags {
            update_len_prefixed(&mut hasher, flag);
        }

        update_len_prefixed(&mut hasher, b"--remap-path-prefix=/fn64-generated");
        hasher.update((compile_flags.len() as u64).to_le_bytes());
        for flag in compile_flags {
            update_len_prefixed(&mut hasher, flag.as_bytes());
        }

        update_len_prefixed(&mut hasher, shard_source.as_bytes());
        format!("{:x}", hasher.finalize())
    }

    fn cached_shard(&self, key: &str) -> Option<PathBuf> {
        let path = self.cache_dir.join(shard_rlib_filename(key));
        validate_cached_artifact(&path, &path.with_extension("rlib.sha256"), key).then_some(path)
    }

    fn compile_or_get_shard(
        &self,
        unit_index: usize,
        shard_source: &str,
        shard_flags: &[&str],
        runtime_link_args: &[std::ffi::OsString],
    ) -> Result<(PathBuf, CacheDisposition), String> {
        let key = self.cache_key(shard_flags, shard_source);
        if let Some(path) = self.cached_shard(&key) {
            return Ok((path, CacheDisposition::Hit));
        }
        let crate_name = shard_crate_name(&key);
        let rlib_filename = shard_rlib_filename(&key);
        let digest_filename = format!("{rlib_filename}.sha256");
        let cached_rlib_path = self.cache_dir.join(&rlib_filename);
        let cached_digest_path = self.cache_dir.join(&digest_filename);

        // Stage inside `cache_dir` (same filesystem for atomic `rename`) under
        // fixed `shard.rs` / `libfn64_s_<24-hex>.rlib` basenames so `.rmeta`
        // source maps and archive member headers stay independent of `unit_index`
        // and staging path.
        let staging = TempDirGuard::create(&self.cache_dir, SHARD_STAGING_PREFIX)?;
        let shard_source_path = staging.path().join("shard.rs");
        std::fs::write(&shard_source_path, shard_source)
            .map_err(|error| format!("writing shard {unit_index} source: {error}"))?;
        let staging_rlib_path = staging.path().join(&rlib_filename);

        let mut args: Vec<std::ffi::OsString> = Vec::with_capacity(
            shard_flags.len() + runtime_link_args.len() + 5,
        );
        args.extend(shard_flags.iter().map(std::ffi::OsString::from));
        args.push("--crate-name".into());
        args.push(crate_name.into());
        args.extend(runtime_link_args.iter().cloned());
        args.push("-o".into());
        args.push(staging_rlib_path.as_os_str().to_os_string());
        args.push(shard_source_path.as_os_str().to_os_string());
        let mut command =
            rustc_command_with_args(staging.path(), &staging.path().join("shard.rsp"), &args)?;
        let output = command
            .output()
            .map_err(|error| format!("invoking rustc on shard {unit_index}: {error}"))?;
        refuse_killed_compiler(output.status)?;
        if !output.status.success() {
            return Err(format!(
                "generated shard {unit_index} failed to compile: {}",
                String::from_utf8_lossy(&output.stderr)
                    .trim()
                    .replace('\n', " | ")
                    .chars()
                    .take(2000)
                    .collect::<String>()
            ));
        }

        let staged_bytes = std::fs::read(&staging_rlib_path).map_err(|error| {
            format!("reading staged shard {unit_index} rlib for digest validation: {error}")
        })?;
        if staged_bytes.is_empty() {
            return Err(format!("staged shard {unit_index} rlib is empty"));
        }
        let staged_rlib_sha256 = sha256_hex(&staged_bytes);
        let staging_digest_path = staging.path().join(&digest_filename);
        std::fs::write(&staging_digest_path, format!("{key} {staged_rlib_sha256}\n")).map_err(
            |error| format!("writing staged shard {unit_index} digest sidecar: {error}"),
        )?;

        let publish = |rlib_src: &Path, digest_src: &Path| -> Result<(), String> {
            let _ = std::fs::rename(rlib_src, &cached_rlib_path);
            let _ = std::fs::rename(digest_src, &cached_digest_path);
            Ok(())
        };
        publish(&staging_rlib_path, &staging_digest_path)?;
        if !validate_cached_artifact(&cached_rlib_path, &cached_digest_path, &key) {
            // Either a corrupt/empty pre-existing file blocked `rename` (e.g.
            // on Windows) or a racing writer left a mismatched sidecar. Clear
            // the stale cache entry, rewrite staged artifacts if moved, and
            // publish once more cleanly.
            let _ = std::fs::remove_file(&cached_rlib_path);
            let _ = std::fs::remove_file(&cached_digest_path);
            if !staging_rlib_path.is_file() {
                std::fs::write(&staging_rlib_path, &staged_bytes).map_err(|error| {
                    format!("re-staging shard {unit_index} rlib after invalid cache entry: {error}")
                })?;
            }
            if !staging_digest_path.is_file() {
                std::fs::write(
                    &staging_digest_path,
                    format!("{key} {staged_rlib_sha256}\n"),
                )
                .map_err(|error| {
                    format!(
                        "re-staging shard {unit_index} digest sidecar after invalid cache entry: {error}"
                    )
                })?;
            }
            std::fs::rename(&staging_rlib_path, &cached_rlib_path).map_err(|error| {
                format!(
                    "publishing validated shard {unit_index} rlib to {}: {error}",
                    cached_rlib_path.display()
                )
            })?;
            std::fs::rename(&staging_digest_path, &cached_digest_path).map_err(|error| {
                format!(
                    "publishing validated shard {unit_index} digest sidecar to {}: {error}",
                    cached_digest_path.display()
                )
            })?;
            if !validate_cached_artifact(&cached_rlib_path, &cached_digest_path, &key) {
                return Err(format!(
                    "cached shard {unit_index} rlib failed post-publish digest validation at {}",
                    cached_rlib_path.display()
                ));
            }
        }
        Ok((cached_rlib_path, CacheDisposition::Miss))
    }
}

fn validate_cached_artifact(rlib_path: &Path, digest_path: &Path, expected_key: &str) -> bool {
    let Ok(sidecar) = std::fs::read_to_string(digest_path) else {
        return false;
    };
    let mut parts = sidecar.split_whitespace();
    let (Some(bound_key), Some(expected_rlib_sha256), None) =
        (parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    if bound_key != expected_key
        || expected_rlib_sha256.len() != 64
        || !expected_rlib_sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return false;
    }
    let Ok(bytes) = std::fs::read(rlib_path) else {
        return false;
    };
    !bytes.is_empty() && sha256_hex(&bytes) == expected_rlib_sha256
}

fn update_len_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn strip_os_prefix(value: &std::ffi::OsStr, prefix: &str) -> Option<std::ffi::OsString> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let rest = value.as_bytes().strip_prefix(prefix.as_bytes())?;
        Some(std::ffi::OsStr::from_bytes(rest).to_owned())
    }
    #[cfg(not(unix))]
    {
        let rest = value.to_str()?.strip_prefix(prefix)?;
        Some(std::ffi::OsString::from(rest))
    }
}

fn fingerprint_extern_rlib(spec: &std::ffi::OsStr) -> Result<(String, [u8; 32]), String> {
    let (name, path) = parse_extern_spec(spec)?;
    let bytes = std::fs::read(&path).map_err(|error| {
        format!(
            "reading runtime rlib `{}` for `--extern {name}`: {error}",
            path.display()
        )
    })?;
    Ok((name, Sha256::digest(&bytes).into()))
}

fn parse_extern_spec(spec: &std::ffi::OsStr) -> Result<(String, PathBuf), String> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bytes = spec.as_bytes();
        let eq = bytes.iter().position(|&byte| byte == b'=').ok_or_else(|| {
            format!(
                "expected `--extern <name>=<path>`, got `{}`",
                spec.to_string_lossy()
            )
        })?;
        let name = std::str::from_utf8(&bytes[..eq]).map_err(|_| {
            format!(
                "non-UTF-8 crate name in `--extern {}`",
                spec.to_string_lossy()
            )
        })?;
        if name.is_empty() || eq + 1 >= bytes.len() {
            return Err(format!(
                "malformed `--extern` specification `{}`",
                spec.to_string_lossy()
            ));
        }
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(&bytes[eq + 1..]));
        Ok((name.to_owned(), path))
    }
    #[cfg(not(unix))]
    {
        let text = spec.to_str().ok_or_else(|| {
            format!(
                "non-UTF-8 `--extern` specification `{}`",
                spec.to_string_lossy()
            )
        })?;
        let (name, path) = text
            .split_once('=')
            .ok_or_else(|| format!("expected `--extern <name>=<path>`, got `{text}`"))?;
        if name.is_empty() || path.is_empty() {
            return Err(format!("malformed `--extern` specification `{text}`"));
        }
        Ok((name.to_owned(), PathBuf::from(path)))
    }
}

fn compile_and_run_harness(
    bank_shards: &[Vec<BankShard>],
    banks: &[MaterializedPackedBank],
    runtime_link_args: &[std::ffi::OsString],
) -> Result<String, String> {
    let temp = TempDirGuard::create(&std::env::temp_dir(), "fn64-rom-recompile")?;

    // Flatten in fixed (bank, shard) order -- deterministic across runs
    // since `bank_shards` was built by iterating `materialized` in its own
    // already-deterministic order.
    let shards: Vec<BankShard> = bank_shards.iter().flatten().cloned().collect();

    // Split the generated code into bounded compile units (see
    // MAX_COMPILE_UNIT_WORDS) rather than one translation unit: rustc's
    // compile time on the whole-ROM dispatch match does not scale linearly,
    // and one unbounded unit does not finish on real ROMs. Splitting
    // *emission* itself (see MAX_SHARD_WORDS / plan_bank_shards) is what
    // keeps any one shard from being the giant single function that used to
    // hit rustc's LLVM cliff regardless of unit grouping; this pass is the
    // compile-parallelism/incrementality layer on top of that.
    let units = plan_compile_units(&shards);

    let flags = BuildProfile::Gate.flags();
    let compiled = compile_shards(&units, &shards, &flags, runtime_link_args, None)?;
    let driver_source = render_driver_source(&units, &shards, banks);
    let binary = link_driver(
        &temp,
        &driver_source,
        &compiled.rlibs,
        &flags.driver,
        runtime_link_args,
    )?;
    let run = Command::new(&binary)
        .output()
        .map_err(|error| format!("running the generated runner: {error}"))?;
    if !run.status.success() {
        return Err(format!(
            "generated runner exited {}: {}",
            run.status,
            String::from_utf8_lossy(&run.stderr)
                .trim()
                .replace('\n', " | ")
        ));
    }
    Ok(String::from_utf8_lossy(&run.stdout).trim().to_owned())
}

const COMPILER_KILLED: &str = "a signal ended the compiler";

/// A compiler the system or the user stopped says nothing about the ROM.
fn refuse_killed_compiler(status: std::process::ExitStatus) -> Result<(), String> {
    match status.code() {
        Some(_) => Ok(()),
        None => Err(format!("{COMPILER_KILLED}: {status}")),
    }
}

struct CompiledShards {
    rlibs: Vec<PathBuf>,
    hits: usize,
}

type ShardOutcome = Result<(PathBuf, CacheDisposition), String>;

fn compile_shards(
    units: &[CompileUnit],
    shards: &[BankShard],
    flags: &CompilerFlags,
    runtime_link_args: &[std::ffi::OsString],
    detected_c_compiler: Option<&c_object::DetectedCompiler>,
) -> Result<CompiledShards, String> {
    let objects = shards
        .iter()
        .any(|s| s.c_wrapper.is_some())
        .then(|| {
            let compiler = match detected_c_compiler {
                Some(compiler) => compiler.clone(),
                None => c_object::detect_compiler()?,
            };
            c_object::Cache::with_compiler(default_rlib_cache_dir(), compiler)
        })
        .transpose()?;
    let cache = shards
        .iter()
        .any(|s| s.c_wrapper.is_none())
        .then(|| ShardCacheContext::new(default_rlib_cache_dir(), runtime_link_args))
        .transpose()?;
    let worker_count = shard_worker_count(shard_compile_jobs()?, units.len());
    run_scheduled_shards(units, shards, worker_count, |unit_index, unit| {
        // Shards never call into one another. Only the driver links them all.
        let shard_source = render_shard_source(unit, shards);
        if shards[unit.shard_indices[0]].c_wrapper.is_some() {
            return objects
                .as_ref()
                .expect("C cache")
                .compile(unit_index, &shard_source);
        }
        cache.as_ref().expect("Rust cache").compile_or_get_shard(
            unit_index,
            &shard_source,
            &flags.shard,
            runtime_link_args,
        )
    })
}

fn run_scheduled_shards<F>(
    units: &[CompileUnit],
    shards: &[BankShard],
    worker_count: usize,
    compile_unit: F,
) -> Result<CompiledShards, String>
where
    F: Fn(usize, &CompileUnit) -> ShardOutcome + Sync,
{
    // Compile independent shard crates with bounded parallelism so multi-unit
    // ROMs don't serialize `rustc` onto one core. Each unit writes its result
    // into its fixed index slot so `shard_rlibs` order remains strictly
    // deterministic; real compiler errors always take precedence over unrun
    // `None` slots left by early abort.
    let schedule = schedule_units_longest_first(units, shards);
    let next_slot = std::sync::atomic::AtomicUsize::new(0);
    let failed = std::sync::atomic::AtomicBool::new(false);
    let results: Vec<std::sync::Mutex<Option<ShardOutcome>>> = (0..units.len())
        .map(|_| std::sync::Mutex::new(None))
        .collect();
    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| loop {
                if failed.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                let slot = next_slot.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(&unit_index) = schedule.get(slot) else {
                    break;
                };
                let outcome = compile_unit(unit_index, &units[unit_index]);
                if outcome.is_err() {
                    failed.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                *results[unit_index].lock().unwrap() = Some(outcome);
            });
        }
    });
    let mut hits = 0;
    let mut shard_rlibs = Vec::with_capacity(units.len());
    let mut killed_err = None;
    let mut first_err = None;
    let mut missing = None;
    for (unit_index, slot) in results.into_iter().enumerate() {
        match slot.into_inner().unwrap() {
            Some(Ok((rlib, disposition))) => {
                hits += usize::from(disposition == CacheDisposition::Hit);
                shard_rlibs.push(rlib);
            }
            Some(Err(err)) => {
                if err.starts_with(COMPILER_KILLED) {
                    killed_err.get_or_insert(err);
                } else {
                    first_err.get_or_insert(err);
                }
            }
            None => {
                missing.get_or_insert_with(|| {
                    format!("shard {unit_index} compilation produced no result")
                });
            }
        }
    }
    if let Some(err) = killed_err.or(first_err).or(missing) {
        return Err(err);
    }

    Ok(CompiledShards {
        rlibs: shard_rlibs,
        hits,
    })
}

fn rustc_program() -> std::ffi::OsString {
    std::env::var_os("RUSTC")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| std::ffi::OsString::from("rustc"))
}

fn parse_rustc_host_triple(vv_stdout: &str) -> Option<String> {
    vv_stdout.lines().find_map(|line| {
        let trimmed = line.trim();
        let rest = trimmed.strip_prefix("host:")?;
        let triple = rest.trim();
        (!triple.is_empty()).then(|| triple.to_owned())
    })
}

fn is_windows_gnullvm_triple(triple: &str) -> bool {
    triple.ends_with("-pc-windows-gnullvm")
}

fn extract_explicit_target_arg(args: &[std::ffi::OsString]) -> Option<String> {
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].to_string_lossy();
        if arg == "--target" {
            if let Some(next) = args.get(index + 1) {
                let value = next.to_string_lossy();
                if !value.is_empty() {
                    return Some(value.into_owned());
                }
            }
            index += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--target=") {
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
        index += 1;
    }
    None
}

fn has_explicit_linker_override(args: &[std::ffi::OsString]) -> bool {
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].to_string_lossy();
        if arg == "-C" {
            if let Some(next) = args.get(index + 1) {
                let value = next.to_string_lossy();
                if value.starts_with("linker=") || value.starts_with("linker-flavor=") {
                    return true;
                }
            }
            index += 2;
            continue;
        }
        if arg.starts_with("-Clinker=") || arg.starts_with("-Clinker-flavor=") {
            return true;
        }
        index += 1;
    }
    false
}

/// Emit stable Rust 1.100.0 self-contained LLD linking flags for `*-pc-windows-gnullvm`
/// so clean Windows hosts without Visual Studio or `x86_64-w64-mingw32-clang` link
/// directly through the Layer 2 sysroot's bundled `rust-lld.exe` / `ld.lld.exe` and
/// `lib/rustlib/<target>/lib/self-contained/` MinGW UCRT stubs.
///
/// Notes verified against `rustc 1.100.0`:
/// - `rust-lld.exe` / `lld.exe` require `-flavor gnu` (injected by `-C linker-flavor=ld.lld`).
/// - `gcc-ld/ld.lld.exe` already injects `-flavor gnu` internally and rejects `-flavor`,
///   so it pairs with `-C linker-flavor=ld`.
/// - Non-`windows-gnullvm` targets return an empty vec (zero impact on macOS/Linux/MSVC).
fn resolve_gnullvm_self_contained_link_args_with(
    target_triple: &str,
    host_triple: Option<&str>,
    sysroot: Option<&Path>,
    is_file: impl Fn(&Path) -> bool,
) -> Vec<std::ffi::OsString> {
    if !is_windows_gnullvm_triple(target_triple) {
        return Vec::new();
    }

    let push_pair = |flavor: &str, linker: std::ffi::OsString| -> Vec<std::ffi::OsString> {
        let mut linker_opt = std::ffi::OsString::from("linker=");
        linker_opt.push(linker);
        vec![
            std::ffi::OsString::from("-C"),
            std::ffi::OsString::from(format!("linker-flavor={flavor}")),
            std::ffi::OsString::from("-C"),
            linker_opt,
            std::ffi::OsString::from("-C"),
            std::ffi::OsString::from("link-self-contained=yes"),
        ]
    };

    if let Some(root) = sysroot {
        let mut multi_flavor_candidates = vec![
            root.join("lib")
                .join("rustlib")
                .join(target_triple)
                .join("bin")
                .join("rust-lld.exe"),
        ];
        if let Some(host) = host_triple.filter(|h| *h != target_triple) {
            multi_flavor_candidates.push(
                root.join("lib")
                    .join("rustlib")
                    .join(host)
                    .join("bin")
                    .join("rust-lld.exe"),
            );
        }
        multi_flavor_candidates.push(root.join("bin").join("rust-lld.exe"));
        multi_flavor_candidates.push(root.join("bin").join("lld.exe"));

        for candidate in multi_flavor_candidates {
            if is_file(&candidate) {
                return push_pair("ld.lld", candidate.into_os_string());
            }
        }

        let mut gnu_wrapper_candidates = vec![
            root.join("lib")
                .join("rustlib")
                .join(target_triple)
                .join("bin")
                .join("gcc-ld")
                .join("ld.lld.exe"),
        ];
        if let Some(host) = host_triple.filter(|h| *h != target_triple) {
            gnu_wrapper_candidates.push(
                root.join("lib")
                    .join("rustlib")
                    .join(host)
                    .join("bin")
                    .join("gcc-ld")
                    .join("ld.lld.exe"),
            );
        }
        for candidate in gnu_wrapper_candidates {
            if is_file(&candidate) {
                return push_pair("ld", candidate.into_os_string());
            }
        }
    }

    // `rustc` prepends `<sysroot>/lib/rustlib/<host>/bin` to linker PATH, so
    // `rust-lld.exe` resolves from the active gnullvm toolchain even when the
    // sysroot path could not be probed directly.
    push_pair("ld.lld", std::ffi::OsString::from("rust-lld.exe"))
}

fn query_rustc_host_and_sysroot() -> Result<(String, PathBuf), String> {
    let program = rustc_program();
    let vv = Command::new(&program)
        .arg("-vV")
        .env("RUSTUP_AUTO_INSTALL", "0")
        .output()
        .map_err(|error| format!("invoking `rustc -vV`: {error}"))?;
    if !vv.status.success() {
        return Err(format!(
            "`rustc -vV` exited {}: {}",
            vv.status,
            String::from_utf8_lossy(&vv.stderr).trim()
        ));
    }
    let host = parse_rustc_host_triple(&String::from_utf8_lossy(&vv.stdout))
        .ok_or_else(|| "could not parse `host:` triple from `rustc -vV`".to_owned())?;

    let sysroot_out = Command::new(&program)
        .args(["--print", "sysroot"])
        .env("RUSTUP_AUTO_INSTALL", "0")
        .output()
        .map_err(|error| format!("invoking `rustc --print sysroot`: {error}"))?;
    if !sysroot_out.status.success() {
        return Err(format!(
            "`rustc --print sysroot` exited {}: {}",
            sysroot_out.status,
            String::from_utf8_lossy(&sysroot_out.stderr).trim()
        ));
    }
    let sysroot = PathBuf::from(String::from_utf8_lossy(&sysroot_out.stdout).trim());
    Ok((host, sysroot))
}

fn build_driver_link_args(
    driver_flags: &[&str],
    runtime_link_args: &[std::ffi::OsString],
    shard_rlibs: &[PathBuf],
    binary: &Path,
    driver_source_path: &Path,
    rustc_host: &str,
    rustc_sysroot: Option<&Path>,
    is_file: impl Fn(&Path) -> bool,
) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = Vec::with_capacity(
        driver_flags.len() + runtime_link_args.len() + shard_rlibs.len() * 2 + 10,
    );
    args.extend(driver_flags.iter().map(std::ffi::OsString::from));
    args.extend(runtime_link_args.iter().cloned());
    if !has_explicit_linker_override(&args) {
        let explicit_target = extract_explicit_target_arg(&args);
        let effective_target = explicit_target.as_deref().unwrap_or(rustc_host);
        args.extend(resolve_gnullvm_self_contained_link_args_with(
            effective_target,
            Some(rustc_host),
            rustc_sysroot,
            is_file,
        ));
    }
    for (unit_index, shard_rlib_path) in shard_rlibs.iter().enumerate() {
        if shard_rlib_path
            .extension()
            .is_some_and(|ext| ext == "o" || ext == "obj")
        {
            let mut arg = std::ffi::OsString::from("link-arg=");
            arg.push(shard_rlib_path);
            args.push("-C".into());
            args.push(arg);
            continue;
        }
        let mut spec = std::ffi::OsString::from(format!("shard_{unit_index}="));
        spec.push(shard_rlib_path);
        args.push("--extern".into());
        args.push(spec);
    }
    args.push("-o".into());
    args.push(binary.as_os_str().to_os_string());
    args.push(driver_source_path.as_os_str().to_os_string());
    args
}

fn link_driver(
    temp: &TempDirGuard,
    driver_source: &str,
    shard_rlibs: &[PathBuf],
    driver_flags: &[&str],
    runtime_link_args: &[std::ffi::OsString],
) -> Result<PathBuf, String> {
    let driver_source_path = temp.path().join("generated_runner.rs");
    std::fs::write(&driver_source_path, driver_source)
        .map_err(|error| format!("writing generated runner source: {error}"))?;
    let binary = temp
        .path()
        .join(format!("generated_runner{}", std::env::consts::EXE_SUFFIX));
    let (rustc_host, rustc_sysroot) = query_rustc_host_and_sysroot()?;
    let args = build_driver_link_args(
        driver_flags,
        runtime_link_args,
        shard_rlibs,
        &binary,
        &driver_source_path,
        &rustc_host,
        Some(&rustc_sysroot),
        |path| path.is_file(),
    );
    let mut command =
        rustc_command_with_args(temp.path(), &temp.path().join("driver.rsp"), &args)?;
    let output = command
        .output()
        .map_err(|error| format!("invoking rustc on the generated runner: {error}"))?;
    refuse_killed_compiler(output.status)?;
    if !output.status.success() {
        let report = std::env::var_os("FN64_RECOMPILE_REPORT").map(PathBuf::from);
        return Err(link_failure(report.as_deref(), &output.stderr));
    }
    Ok(binary)
}

fn link_failure(report: Option<&Path>, stderr: &[u8]) -> String {
    let diagnostic = String::from_utf8_lossy(stderr);
    let prefix = "generated runner failed to compile";
    let Some(report) = report else {
        return format!("{prefix}: {diagnostic}");
    };
    let log = report.with_added_extension(format!("link.{}.log", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    use std::io::Write as _;
    if let Err(error) = options
        .open(&log)
        .and_then(|mut file| file.write_all(stderr))
    {
        return format!("{prefix} (saving linker log failed: {error}): {diagnostic}");
    }
    let summary = diagnostic.lines().next().unwrap_or("no linker output");
    format!("{prefix}: {summary} (full stderr in {})", log.display())
}

fn default_shard_compile_jobs(available_parallelism: usize) -> usize {
    if available_parallelism <= 8 {
        available_parallelism.max(1)
    } else {
        available_parallelism.saturating_sub(2).max(8)
    }
}

fn shard_worker_count(jobs: usize, unit_count: usize) -> usize {
    jobs.min(unit_count.max(1)).max(1)
}

fn unit_source_bytes(unit: &CompileUnit, shards: &[BankShard]) -> usize {
    GENERATED_PRELUDE.len()
        + unit
            .shard_indices
            .iter()
            .map(|&index| shards[index].source.len() + 1)
            .sum::<usize>()
}

/// Schedule compile units longest-first (rendered Rust byte length descending)
/// so the slowest shards start first and shrink tail latency. Equal sizes
/// break ties by ascending unit index for determinism.
fn schedule_units_longest_first(units: &[CompileUnit], shards: &[BankShard]) -> Vec<usize> {
    let mut order: Vec<(usize, usize)> = units
        .iter()
        .enumerate()
        .map(|(unit_index, unit)| (unit_source_bytes(unit, shards), unit_index))
        .collect();
    order.sort_by(|&(bytes_a, idx_a), &(bytes_b, idx_b)| {
        bytes_b.cmp(&bytes_a).then_with(|| idx_a.cmp(&idx_b))
    });
    order.into_iter().map(|(_, unit_index)| unit_index).collect()
}

fn shard_compile_jobs() -> Result<usize, String> {
    match std::env::var("FN64_RECOMPILE_JOBS") {
        Ok(raw) => parse_recompile_jobs(&raw),
        Err(std::env::VarError::NotPresent) => Ok(default_shard_compile_jobs(
            std::thread::available_parallelism()
                .map(|count| count.get())
                .unwrap_or(1),
        )),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err("FN64_RECOMPILE_JOBS is not valid UTF-8".to_owned())
        }
    }
}

fn parse_recompile_jobs(raw: &str) -> Result<usize, String> {
    match raw.parse::<usize>() {
        Ok(jobs) if jobs >= 1 => Ok(jobs),
        _ => Err(format!("FN64_RECOMPILE_JOBS must be a positive integer, got {raw:?}")),
    }
}

/// Threshold above which `rustc` arguments are passed via `@<file>` on Unix.
/// Windows `CreateProcessW` caps command lines at 32,767 UTF-16 code units, so
/// Windows always uses a response file to avoid `os error 206` with per-crate
/// Cargo artifact directories and large shard counts.
const RUSTC_RESPONSE_FILE_THRESHOLD: usize = 16 * 1024;

/// Serialize `rustc` arguments for `@<file>`: one literal UTF-8 argument per
/// line, newline-delimited, with no shell quoting or backslash escaping.
fn format_rustc_response_file(args: &[std::ffi::OsString]) -> Result<String, String> {
    let mut body = String::new();
    for arg in args {
        let text = arg.to_str().ok_or_else(|| {
            format!(
                "rustc response-file argument is not valid UTF-8: `{}`",
                arg.to_string_lossy()
            )
        })?;
        if text.contains('\n') || text.contains('\r') {
            return Err(format!(
                "rustc response-file argument contains embedded newline: `{text:?}`"
            ));
        }
        body.push_str(text);
        body.push('\n');
    }
    Ok(body)
}

fn rustc_command_with_args(
    source_dir: &Path,
    response_file_path: &Path,
    args: &[std::ffi::OsString],
) -> Result<Command, String> {
    let mut full_args = Vec::with_capacity(args.len() + 2);
    // Rust panic locations and rlib metadata would otherwise embed the per-run directory.
    let mut remap = source_dir.as_os_str().to_owned();
    remap.push("=/fn64-generated");
    full_args.push(std::ffi::OsString::from("--remap-path-prefix"));
    full_args.push(remap);
    full_args.extend(args.iter().cloned());

    let total_bytes: usize = full_args
        .iter()
        .map(|arg| arg.as_encoded_bytes().len() + 3)
        .sum();
    let mut command = Command::new(rustc_program());
    command.env("RUSTUP_AUTO_INSTALL", "0");
    if cfg!(windows) || total_bytes > RUSTC_RESPONSE_FILE_THRESHOLD {
        let body = format_rustc_response_file(&full_args)?;
        std::fs::write(response_file_path, body).map_err(|error| {
            format!(
                "writing rustc response file {}: {error}",
                response_file_path.display()
            )
        })?;
        let mut at_arg = std::ffi::OsString::from("@");
        at_arg.push(response_file_path);
        command.arg(at_arg);
    } else {
        command.args(&full_args);
    }
    Ok(command)
}

#[cfg(test)]
fn generated_rustc(source_dir: &Path) -> Command {
    // Rust panic locations and rlib metadata would otherwise embed the per-run directory.
    let mut remap = source_dir.as_os_str().to_owned();
    remap.push("=/fn64-generated");
    let mut command = Command::new(rustc_program());
    command.env("RUSTUP_AUTO_INSTALL", "0");
    command.arg("--remap-path-prefix").arg(remap);
    command
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_discover::block_pack::MaterializedPackedBlock;

    #[test]
    fn only_unsupported_captures_skip_the_runner_build() {
        for count in [1, u64::MAX] {
            assert_eq!(
                run_unless_capture_refused(true, count, || panic!("unexpected runner build")),
                Ok(None)
            );
        }
        for (captured, unsupported) in [(false, 0), (false, 1), (true, 0)] {
            assert_eq!(
                run_unless_capture_refused(captured, unsupported, || Ok("probe".into())),
                Ok(Some("probe".into()))
            );
            assert_eq!(
                run_unless_capture_refused(captured, unsupported, || Err("build error".into())),
                Err("build error".into())
            );
        }
    }

    #[test]
    fn link_failure_preserves_the_entire_diagnostic_privately() {
        let temp = TempDirGuard::create(&std::env::temp_dir(), "fn64-link").unwrap();
        let report = temp.path().join("receipt.json");
        let stderr = format!("cc failed\n{}\nld: final cause\n", "x".repeat(4096));
        let summary = link_failure(Some(&report), stderr.as_bytes());
        let log = report.with_added_extension(format!("link.{}.log", std::process::id()));
        assert!(summary.contains("cc failed"));
        assert!(!summary.contains("final cause"));
        assert_eq!(std::fs::read(&log).unwrap(), stderr.as_bytes());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(log.metadata().unwrap().permissions().mode() & 0o077, 0);
        }
        assert!(link_failure(None, stderr.as_bytes()).contains("ld: final cause"));
        assert!(link_failure(Some(&report), b"second").contains("saving linker log failed"));
        assert_eq!(std::fs::read(&log).unwrap(), stderr.as_bytes());
    }

    #[test]
    fn recompile_jobs_accepts_only_positive_integers() {
        assert_eq!(parse_recompile_jobs("6"), Ok(6));
        assert_eq!(parse_recompile_jobs("1"), Ok(1));
        assert_eq!(parse_recompile_jobs("12"), Ok(12));
        assert_eq!(parse_recompile_jobs("16"), Ok(16));
        for bad in ["0", "-1", "", " 6", "six", "6.0"] {
            assert!(parse_recompile_jobs(bad).is_err(), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn shard_compile_jobs_scales_past_eight() {
        assert_eq!(default_shard_compile_jobs(0), 1);
        assert_eq!(default_shard_compile_jobs(1), 1);
        assert_eq!(default_shard_compile_jobs(2), 2);
        assert_eq!(default_shard_compile_jobs(4), 4);
        assert_eq!(default_shard_compile_jobs(8), 8);
        assert_eq!(default_shard_compile_jobs(9), 8);
        assert_eq!(default_shard_compile_jobs(10), 8);
        assert_eq!(default_shard_compile_jobs(14), 12);
        assert_eq!(default_shard_compile_jobs(18), 16);

        assert_eq!(shard_worker_count(16, 89), 16);
        assert_eq!(shard_worker_count(12, 68), 12);
        assert_eq!(shard_worker_count(16, 5), 5);
        assert_eq!(shard_worker_count(16, 0), 1);
        assert_eq!(shard_worker_count(0, 5), 1);
    }

    #[test]
    fn schedule_units_longest_first_orders_by_source_bytes_descending() {
        let shard = |idx: usize, len: usize| BankShard {
            bank_index: 0,
            shard_index: idx,
            start_va: 0x8000_0000 + (idx as u32) * 0x100,
            end_va: 0x8000_0000 + (idx as u32) * 0x100 + 4,
            c_wrapper: None,
            source: "x".repeat(len),
        };
        let shards = vec![
            shard(0, 100),
            shard(1, 500),
            shard(2, 200),
            shard(3, 300),
            shard(4, 500),
        ];
        // Unit 0: 100 bytes; Unit 1: 500 bytes; Unit 2: 200 + 300 = 500 (+1 newline = 501); Unit 3: 500 bytes.
        let units = vec![
            CompileUnit {
                shard_indices: vec![0],
            },
            CompileUnit {
                shard_indices: vec![1],
            },
            CompileUnit {
                shard_indices: vec![2, 3],
            },
            CompileUnit {
                shard_indices: vec![4],
            },
        ];
        for unit in &units {
            assert_eq!(
                unit_source_bytes(unit, &shards),
                render_shard_source(unit, &shards).len()
            );
        }
        assert_eq!(schedule_units_longest_first(&units, &shards), vec![2, 1, 3, 0]);
        assert_eq!(schedule_units_longest_first(&[], &shards), Vec::<usize>::new());
    }

    #[test]
    fn longest_first_failure_preserves_compiler_error_over_unrun_slots() {
        // Unit 11 is the longest and runs first; when it fails, unit 0 is still
        // queued (`None`). The real compiler error (and COMPILER_KILLED prefix)
        // must win instead of "shard 0 compilation produced no result".
        let shards: Vec<BankShard> = (0..12)
            .map(|i| BankShard {
                bank_index: 0,
                shard_index: i,
                start_va: 0x8000_0000 + (i as u32) * 0x100,
                end_va: 0x8000_0000 + (i as u32) * 0x100 + 4,
                c_wrapper: None,
                source: "x".repeat(100 * (i + 1)),
            })
            .collect();
        let units: Vec<CompileUnit> = (0..12)
            .map(|i| CompileUnit {
                shard_indices: vec![i],
            })
            .collect();

        // Happy path: rlibs come back in ascending unit_index order despite
        // descending schedule order.
        let ok = run_scheduled_shards(&units, &shards, 4, |unit_index, _| {
            Ok((
                PathBuf::from(format!("unit_{unit_index}.rlib")),
                CacheDisposition::Miss,
            ))
        })
        .unwrap();
        let expected_paths: Vec<PathBuf> = (0..12)
            .map(|i| PathBuf::from(format!("unit_{i}.rlib")))
            .collect();
        assert_eq!(ok.rlibs, expected_paths);

        // Failure path: both 1-worker (deterministic immediate abort) and
        // 4-worker (barrier forces siblings to stay in flight while unit 11
        // fails and unit 0 remains unrun).
        for (workers, failing_err, expected_prefix) in [
            (
                1,
                format!("{COMPILER_KILLED}: signal: 9 (SIGKILL)"),
                COMPILER_KILLED,
            ),
            (
                4,
                format!("{COMPILER_KILLED}: signal: 9 (SIGKILL)"),
                COMPILER_KILLED,
            ),
            (
                1,
                "generated shard 11 failed to compile: error: the real diagnostic".to_owned(),
                "generated shard 11 failed to compile",
            ),
            (
                4,
                "generated shard 11 failed to compile: error: the real diagnostic".to_owned(),
                "generated shard 11 failed to compile",
            ),
        ] {
            let barrier = std::sync::Barrier::new(workers);
            let err = run_scheduled_shards(&units, &shards, workers, |unit_index, _| {
                if unit_index >= 12 - workers {
                    barrier.wait();
                }
                if unit_index == 11 {
                    return Err(failing_err.clone());
                }
                Ok((
                    PathBuf::from(format!("unit_{unit_index}.rlib")),
                    CacheDisposition::Miss,
                ))
            })
            .err()
            .expect("unit 11 failure must fail the run");
            assert!(
                err.starts_with(expected_prefix),
                "workers={workers}: got {err:?}, expected prefix {expected_prefix:?}"
            );
        }

        // Concurrent signal kill + ordinary compile error: COMPILER_KILLED wins
        // so a transient kill is never persisted as a ROM compile failure.
        let barrier = std::sync::Barrier::new(2);
        let err = run_scheduled_shards(&units, &shards, 2, |unit_index, _| {
            if unit_index >= 10 {
                barrier.wait();
            }
            if unit_index == 11 {
                return Err(format!("{COMPILER_KILLED}: signal: 9 (SIGKILL)"));
            }
            if unit_index == 10 {
                return Err("generated shard 10 failed to compile: truncated".to_owned());
            }
            Ok((
                PathBuf::from(format!("unit_{unit_index}.rlib")),
                CacheDisposition::Miss,
            ))
        })
        .err()
        .unwrap();
        assert!(
            err.starts_with(COMPILER_KILLED),
            "expected COMPILER_KILLED to win over ordinary error, got {err:?}"
        );
    }

    fn fixture_cache() -> ShardCacheContext {
        ShardCacheContext {
            cache_dir: PathBuf::new(),
            rustc_vv: b"fixture".to_vec(),
            runtime_rlib_fingerprints: Vec::new(),
            extra_link_flags: Vec::new(),
        }
    }

    #[test]
    fn every_generated_profile_has_a_distinct_shard_cache_key() {
        use clap::ValueEnum;
        let cache = fixture_cache();
        let mut keys = BTreeSet::new();
        for profile in BuildProfile::value_variants() {
            let key = cache.cache_key(&profile.flags().shard, "same emitted code");
            assert!(keys.insert(key), "duplicate key for {profile:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn new_staging_and_cache_directories_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let temp = TempDirGuard::create(&std::env::temp_dir(), "fn64-private").unwrap();
        let cache = temp.path().join("cache");
        create_private_dir(&cache, true).unwrap();
        for path in [temp.path(), cache.as_path()] {
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o077, 0);
        }
    }

    #[test]
    fn generated_library_bytes_are_independent_of_temporary_directory() {
        let root = TempDirGuard::create(&std::env::temp_dir(), "fn64-rlib-repro").unwrap();
        let compile = |name: &str| {
            let dir = root.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let source = dir.join("probe.rs");
            let library = dir.join("libprobe.rlib");
            std::fs::write(&source, "pub fn location() -> &'static str { file!() }").unwrap();
            let result = generated_rustc(&dir)
                .args(BuildProfile::Gate.flags().shard)
                .args(["--crate-name", "probe", "-o"])
                .arg(&library)
                .arg(source)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            sha256_hex(&std::fs::read(library).unwrap())
        };
        assert_eq!(compile("first"), compile("second"));
    }

    /// One block of `words` MIPS words at `start_va`. The final word is a
    /// `jr $ra`, so a split whose boundary lands just before it must supply
    /// the following word as `delay_lookahead`.
    pub(super) fn bank(start_va: u32, words: usize) -> MaterializedPackedBank {
        let mut body: Vec<u32> = (0..words).map(|index| 0x2408_0000 | index as u32).collect();
        if words >= 2 {
            body[words - 2] = 0x03e0_0008; // jr $ra
            body[words - 1] = 0x0000_0000; // its delay slot
        }
        MaterializedPackedBank {
            bank: "boot".to_string(),
            bank_id: 0x1234_5678_9abc_def0,
            blocks: vec![MaterializedPackedBlock {
                start_va,
                words: body,
            }],
        }
    }

    #[test]
    fn runner_digest_preserves_shard_and_bank_separators() {
        let mut banks: Vec<Vec<BankShard>> = Vec::new();
        for index in 0..=2 {
            if index > 0 {
                banks.push(
                    plan_bank_shards_with_bound(&bank(0x8000_0400, 16), index - 1, 8).unwrap(),
                );
            }
            let joined = banks
                .iter()
                .flatten()
                .map(|shard| shard.source.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(runner_digest(&banks), sha256_hex(joined.as_bytes()));
        }
    }

    #[test]
    fn field_shards_check_live_words_without_changing_gate_geometry() {
        let bank = bank(0x8000_0400, 16);
        let gate = plan_bank_shards_with_bound(&bank, 0, 8).unwrap();
        let live = emit_bank_shards(&bank, 0, 8, ExecutionImage::Live).unwrap();
        assert_eq!(live.len(), 2);
        assert_eq!(live.len(), gate.len());
        let cache = fixture_cache();
        let flags = BuildProfile::Gate.flags();
        for (probe, field) in gate.iter().zip(&live) {
            assert_eq!(probe.start_va, field.start_va);
            assert_eq!(probe.end_va, field.end_va);
            assert_eq!(probe.fn_name(), field.fn_name());
            assert!(!probe.source.contains("verify_precompiled_instruction_word"));
            assert!(field.source.contains("verify_precompiled_instruction_word"));
            assert_ne!(
                cache.cache_key(&flags.shard, &probe.source),
                cache.cache_key(&flags.shard, &field.source)
            );
        }
    }

    /// The field image runs beside host bindings the runtime installs, so an
    /// in-bank link call must still ask the runtime (host first) rather than
    /// jump straight to the guest copy. The probe
    /// image has no host catalog and keeps its direct transfers.
    #[test]
    fn field_shards_resolve_in_bank_link_calls_at_run_time() {
        const CALLEE: u32 = 0x8000_0420;
        let mut bank = bank(0x8000_0400, 16);
        let body = &mut bank.blocks[0].words;
        body[2] = 0x0c00_0000 | ((CALLEE & 0x0fff_ffff) >> 2); // jal CALLEE
        body[5] = 0x0411_0002; // bal CALLEE
        let call = format!("target_pc: GuestPc::new({CALLEE:#010X}), resume");
        let transfer = format!("GuestPc::new({CALLEE:#010X})))");

        let live = emit_bank_shards(&bank, 0, 16, ExecutionImage::Live).unwrap();
        let [field] = live.as_slice() else {
            panic!("expected one field shard");
        };
        assert_eq!(field.source.matches(&call).count(), 2, "{}", field.source);
        assert!(!field.source.contains(&transfer), "{}", field.source);

        let gate = plan_bank_shards_with_bound(&bank, 0, 16).unwrap();
        let [probe] = gate.as_slice() else {
            panic!("expected one probe shard");
        };
        assert!(!probe.source.contains(&call), "{}", probe.source);
        assert!(probe.source.contains(&transfer), "{}", probe.source);
    }

    #[test]
    fn a_block_within_the_bound_emits_exactly_one_shard() {
        let shards = plan_bank_shards_with_bound(&bank(0x8000_0400, 16), 0, 64).unwrap();
        assert_eq!(shards.len(), 1);
        assert_eq!(shards[0].start_va, 0x8000_0400);
        assert_eq!(shards[0].end_va, 0x8000_0400 + 16 * 4);
    }

    /// Exercises [`plan_bank_shards`] directly at the production
    /// `MAX_SHARD_WORDS = 2_048` bound (and [`plan_compile_units`] at
    /// `MAX_COMPILE_UNIT_WORDS = 4_096`).
    #[test]
    fn an_oversized_block_splits_into_contiguous_non_overlapping_shards() {
        assert_eq!(MAX_SHARD_WORDS, 2_048);
        assert_eq!(MAX_COMPILE_UNIT_WORDS, 4_096);

        let total_words = MAX_SHARD_WORDS * 2 + 4;
        let shards = plan_bank_shards(&bank(0x8000_0400, total_words), 0).unwrap();
        assert_eq!(
            shards.len(),
            3,
            "4,100 words at MAX_SHARD_WORDS = 2,048 is 2,048 + 2,048 + 4"
        );

        // Contiguous, ascending, half-open, gapless: a PC in the block must
        // route to exactly one shard.
        assert_eq!(shards[0].start_va, 0x8000_0400);
        assert_eq!(shards[0].end_va, 0x8000_0400 + (MAX_SHARD_WORDS as u32) * 4);
        for pair in shards.windows(2) {
            assert_eq!(
                pair[0].end_va, pair[1].start_va,
                "a gap or overlap would make dispatcher routing ambiguous"
            );
        }
        assert_eq!(
            shards[1].end_va - shards[1].start_va,
            (MAX_SHARD_WORDS as u32) * 4
        );
        assert_eq!(shards[2].end_va, 0x8000_0400 + (total_words as u32) * 4);

        let units = plan_compile_units(&shards);
        assert_eq!(units.len(), 2);
        assert_eq!(units[0].shard_indices, vec![0, 1]);
        assert_eq!(units[1].shard_indices, vec![2]);
    }

    #[test]
    fn field_compile_units_split_finely_by_words_and_shard_count_and_preserve_unproven_boundary() {
        let make_shard = |bank_index, shard_index, words: u32| BankShard {
            bank_index,
            shard_index,
            start_va: 0x8000_0400 + shard_index as u32 * 0x1000,
            end_va: 0x8000_0400 + shard_index as u32 * 0x1000 + words * 4,
            c_wrapper: None,
            source: String::new(),
        };
        // 32 shards * 64 words = 2,048 words -> 2 units of 1,024 words each.
        let shards: Vec<_> = (0..32).map(|i| make_shard(0, i, 64)).collect();
        let units = plan_compile_units_for_field(&shards, usize::MAX);
        assert_eq!(units.len(), 2);
        assert_eq!(units[0].shard_indices.len(), 16);
        assert_eq!(units[1].shard_indices.len(), 16);

        // 80 tiny 4-word shards (320 words < 1,024) still split at MAX_FIELD_UNIT_SHARDS (64).
        let tiny: Vec<_> = (0..80).map(|i| make_shard(0, i, 4)).collect();
        let tiny_units = plan_compile_units_for_field(&tiny, usize::MAX);
        assert_eq!(tiny_units.len(), 2);
        assert_eq!(tiny_units[0].shard_indices.len(), MAX_FIELD_UNIT_SHARDS);
        assert_eq!(tiny_units[1].shard_indices.len(), 80 - MAX_FIELD_UNIT_SHARDS);

        // Adding unproven bank_index >= 1 starts a fresh unit without altering proven units.
        let mut with_unproven = vec![make_shard(0, 0, 64), make_shard(0, 1, 64)];
        let proven_only = plan_compile_units_for_field(&with_unproven, 1);
        with_unproven.push(make_shard(1, 0, 64));
        let split_units = plan_compile_units_for_field(&with_unproven, 1);
        assert_eq!(split_units.len(), 2);
        assert_eq!(split_units[0].shard_indices, proven_only[0].shard_indices);
        assert_eq!(split_units[1].shard_indices, vec![2]);
    }

    #[test]
    fn every_shard_names_a_distinct_runner_function() {
        let shards = plan_bank_shards_with_bound(&bank(0x8000_0400, 20), 3, 8).unwrap();
        let names: std::collections::BTreeSet<String> =
            shards.iter().map(BankShard::fn_name).collect();
        assert_eq!(names.len(), shards.len());
        assert!(names
            .iter()
            .all(|name| name.starts_with("run_rom_bank_3_shard_")));
    }

    /// A bank with no blocks is a caller error, not a silent empty plan.
    #[test]
    fn an_empty_bank_is_rejected() {
        let empty = MaterializedPackedBank {
            bank: "boot".to_string(),
            bank_id: 1,
            blocks: Vec::new(),
        };
        assert!(plan_bank_shards_with_bound(&empty, 0, 64).is_err());
    }

    #[test]
    fn driver_source_emits_sorted_binary_search_dispatch_table() {
        // Two non-adjacent blocks of different lengths separated by a gap; pass
        // the planned shards in reverse order to prove `render_driver_source`
        // flattens `WORDS_0`/`SPANS_0` cleanly, sorts `SHARDS_0` ascending, and
        // omits gap PCs.
        let bank = MaterializedPackedBank {
            bank: "boot".to_string(),
            bank_id: 0x1234_5678_9abc_def0,
            blocks: vec![
                MaterializedPackedBlock {
                    start_va: 0x8000_0400,
                    words: vec![0x03e0_0008, 0x0000_0000],
                },
                MaterializedPackedBlock {
                    start_va: 0x8000_0500,
                    words: vec![0x2408_0001, 0x03e0_0008, 0x0000_0000],
                },
            ],
        };
        let mut shards = plan_bank_shards_with_bound(&bank, 0, 64).unwrap();
        shards.reverse();
        assert_eq!(shards[0].start_va, 0x8000_0500);
        let units = plan_compile_units(&shards);
        let shard_source = render_shard_source(&units[0], &shards);
        assert!(
            !shard_source.contains("type ShardRunner"),
            "shard crates do not use ShardRunner"
        );
        let driver = render_driver_source(&units, &shards, &[bank]);

        assert!(!driver.contains("&[(u32, &[u32])]"));
        assert!(driver.contains(
            "const WORDS_0: &[u32] = &[\n    0x03E00008, 0x00000000,\n    0x24080001, 0x03E00008, 0x00000000,\n];"
        ));
        assert!(driver.contains(
            "const SPANS_0: &[(u32, u32, u32)] = &[\n    (0x80000400, 0, 2),\n    (0x80000500, 2, 3),\n];"
        ));
        assert!(driver.contains("WORDS_0[start..end].to_vec()"));
        assert!(driver.contains("type ShardRunner = fn("));
        assert!(driver.contains("const SHARDS_0: &[(u32, u32, ShardRunner)] = &["));
        assert!(driver.contains("SHARDS_0.binary_search_by"));
        let first_pos = driver
            .find("(0x80000400, 0x80000408, shard_0::run_rom_bank_0_shard_0)")
            .expect("first shard entry present");
        let second_pos = driver
            .find("(0x80000500, 0x8000050C, shard_0::run_rom_bank_0_shard_1)")
            .expect("second shard entry present");
        assert!(first_pos < second_pos, "dispatch table must be ascending");
    }

    #[test]
    fn content_hashed_rlib_cache_hits_and_invalidates_when_source_or_dep_changes() {
        assert_eq!(default_rlib_cache_dir(), std::env::temp_dir().join("r1"));

        let root = TempDirGuard::create(&std::env::temp_dir(), "fn64-rlib-cache-test").unwrap();
        let cache_dir = root.path().join("cache");
        let deps_dir = root.path().join("deps");
        let driver_dir = root.path().join("driver");
        std::fs::create_dir_all(&deps_dir).unwrap();
        std::fs::create_dir_all(&driver_dir).unwrap();

        let compile_mock_runtime = |seed: u32| -> Vec<std::ffi::OsString> {
            let seed_dir = deps_dir.join(format!("seed_{seed}"));
            std::fs::create_dir_all(&seed_dir).unwrap();
            let rt_src = seed_dir.join("mock_rt.rs");
            let rt_rlib = seed_dir.join("libmock_rt.rlib");
            std::fs::write(&rt_src, format!("pub fn seed() -> u32 {{ {seed} }}\n")).unwrap();
            let out = generated_rustc(&seed_dir)
                .args(BuildProfile::Gate.flags().shard)
                .args(["--crate-name", "mock_rt", "-o"])
                .arg(&rt_rlib)
                .arg(&rt_src)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let mut extern_spec = std::ffi::OsString::from("mock_rt=");
            extern_spec.push(&rt_rlib);
            let mut dep_spec = std::ffi::OsString::from("dependency=");
            dep_spec.push(&seed_dir);
            vec![
                std::ffi::OsString::from("--extern"),
                extern_spec,
                std::ffi::OsString::from("-L"),
                dep_spec,
            ]
        };

        fn link_and_run_driver(
            driver_dir: &Path,
            shard_rlib: &Path,
            runtime_args: &[std::ffi::OsString],
            expected: u32,
        ) {
            let drv_src = driver_dir.join("driver.rs");
            let drv_bin = driver_dir.join("driver_bin");
            let body = format!(
                "fn main() {{ assert_eq!(shard_0::run_rom_bank_0_shard_0(), {expected}); }}\n"
            );
            std::fs::write(&drv_src, body).unwrap();
            let mut extern_shard = std::ffi::OsString::from("shard_0=");
            extern_shard.push(shard_rlib);
            let out = generated_rustc(driver_dir)
                .args(BuildProfile::Gate.flags().driver)
                .args(runtime_args)
                .arg("--extern")
                .arg(extern_shard)
                .arg("-o")
                .arg(&drv_bin)
                .arg(&drv_src)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let run = Command::new(&drv_bin).output().unwrap();
            assert!(
                run.status.success(),
                "{}",
                String::from_utf8_lossy(&run.stderr)
            );
        }

        let runtime_args_v1 = compile_mock_runtime(40);
        let flags = BuildProfile::Gate.flags();
        let cache_v1 = ShardCacheContext::new(cache_dir.clone(), &runtime_args_v1).unwrap();
        let source_v1 = "pub fn run_rom_bank_0_shard_0() -> u32 { mock_rt::seed() + 2 }\n";
        let (rlib_miss, first_disp) = cache_v1
            .compile_or_get_shard(0, source_v1, &flags.shard, &runtime_args_v1)
            .unwrap();
        assert_eq!(first_disp, CacheDisposition::Miss);
        assert!(rlib_miss.is_file());
        let first_bytes = std::fs::read(&rlib_miss).unwrap();

        let key_v1 = cache_v1.cache_key(&flags.shard, source_v1);
        assert_eq!(
            rlib_miss.file_name().unwrap().to_str().unwrap(),
            format!("libfn64_s_{}.rlib", &key_v1[..24])
        );

        // A different full 64-hex key sharing the same 24-hex filename prefix
        // must NEVER hit because the `.sha256` sidecar binds the full key.
        let mut colliding_prefix_key = key_v1.clone();
        let flipped = if colliding_prefix_key.ends_with('0') {
            '1'
        } else {
            '0'
        };
        colliding_prefix_key.pop();
        colliding_prefix_key.push(flipped);
        assert_eq!(
            shard_rlib_filename(&key_v1),
            shard_rlib_filename(&colliding_prefix_key)
        );
        assert!(cache_v1.cached_shard(&key_v1).is_some());
        assert!(
            cache_v1.cached_shard(&colliding_prefix_key).is_none(),
            "24-hex prefix collision must be rejected by full 64-hex sidecar check"
        );

        // Staging directories must never linger inside `cache_dir`.
        for entry in std::fs::read_dir(&cache_dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            assert!(
                !entry.file_type().unwrap().is_dir()
                    && !name.starts_with(".s-")
                    && !name.starts_with(".staging-"),
                "leaked staging directory {name}"
            );
        }

        // Second compile with identical inputs hits the cache without rewriting.
        let cache_v1_repeat = ShardCacheContext::new(cache_dir.clone(), &runtime_args_v1).unwrap();
        let (rlib_hit, second_disp) = cache_v1_repeat
            .compile_or_get_shard(7, source_v1, &flags.shard, &runtime_args_v1)
            .unwrap();
        assert_eq!(second_disp, CacheDisposition::Hit);
        assert_eq!(rlib_hit, rlib_miss);
        assert_eq!(std::fs::read(&rlib_hit).unwrap(), first_bytes);
        link_and_run_driver(&driver_dir, &rlib_hit, &runtime_args_v1, 42);

        // Changing shard source invalidates the cache key and produces a new rlib.
        let source_v2 = "pub fn run_rom_bank_0_shard_0() -> u32 { mock_rt::seed() + 9 }\n";
        let (rlib_v2, v2_disp) = cache_v1
            .compile_or_get_shard(0, source_v2, &flags.shard, &runtime_args_v1)
            .unwrap();
        assert_eq!(v2_disp, CacheDisposition::Miss);
        assert_ne!(rlib_v2, rlib_miss);
        link_and_run_driver(&driver_dir, &rlib_v2, &runtime_args_v1, 49);

        // Changing runtime `--extern` `.rlib` bytes also invalidates the cache key.
        let runtime_args_v2 = compile_mock_runtime(100);
        let cache_v2 = ShardCacheContext::new(cache_dir.clone(), &runtime_args_v2).unwrap();
        let (rlib_dep_changed, dep_disp) = cache_v2
            .compile_or_get_shard(0, source_v1, &flags.shard, &runtime_args_v2)
            .unwrap();
        assert_eq!(dep_disp, CacheDisposition::Miss);
        assert_ne!(rlib_dep_changed, rlib_miss);
        link_and_run_driver(&driver_dir, &rlib_dep_changed, &runtime_args_v2, 102);

        // Replacing a cached `.rlib` with a different compatible library must be
        // rejected by digest validation and rebuilt cleanly from source.
        std::fs::copy(&rlib_v2, &rlib_miss).unwrap();
        let (rlib_rebuilt, rebuild_disp) = cache_v1
            .compile_or_get_shard(0, source_v1, &flags.shard, &runtime_args_v1)
            .unwrap();
        assert_eq!(rebuild_disp, CacheDisposition::Miss);
        assert_eq!(rlib_rebuilt, rlib_miss);
        assert_eq!(std::fs::read(&rlib_rebuilt).unwrap(), first_bytes);
        link_and_run_driver(&driver_dir, &rlib_rebuilt, &runtime_args_v1, 42);

        // Removing the digest sidecar also forces a rebuild instead of trusting
        // an unverified `.rlib`.
        let sidecar = cache_dir.join(format!(
            "{}.sha256",
            rlib_miss.file_name().unwrap().to_string_lossy()
        ));
        std::fs::remove_file(&sidecar).unwrap();
        let (rlib_no_sidecar, no_sidecar_disp) = cache_v1
            .compile_or_get_shard(0, source_v1, &flags.shard, &runtime_args_v1)
            .unwrap();
        assert_eq!(no_sidecar_disp, CacheDisposition::Miss);
        assert!(sidecar.is_file());
        link_and_run_driver(&driver_dir, &rlib_no_sidecar, &runtime_args_v1, 42);
    }

    #[test]
    fn driver_probe_steps_across_artificial_same_bank_shard_boundaries() {
        let total_words = MAX_SHARD_WORDS + 300;
        let test_bank = bank(0x8000_0400, total_words);
        let shards = plan_bank_shards(&test_bank, 0).unwrap();
        assert_eq!(
            shards.len(),
            2,
            "2,348 words must split across two artificial shards"
        );
        let units = plan_compile_units(&shards);
        let driver = render_driver_source(&units, &shards, &[test_bank]);
        assert!(
            driver.contains("BlockExit::Transfer(next) if next.bank == bank && run.instructions > 0"),
            "probe must step across same-bank Transfer edges from artificial shard splits"
        );
        assert!(driver.contains("let mut remaining = 4096u32;"));
        assert!(driver.contains("BlockExit::Checkpoint(next)"));
    }

    #[test]
    fn plan_bank_shards_borrows_adjacent_successor_first_word_not_own_first_word() {
        // Block A starts with a control transfer (`j 0x8000_0400`) and ends
        // with a severed control transfer (`jr $ra`) whose architectural delay
        // slot is the first word of adjacent Block B (`addiu $v0, $zero, 7`).
        // Keying `next_block_first_word` by `end_va` instead of `start_va`
        // previously borrowed Block A's OWN first word (`j`) as the delay slot!
        let j_self: u32 = 0x0800_0100; // j 0x8000_0400
        let nop: u32 = 0x0000_0000;
        let jr_ra: u32 = 0x03e0_0008;
        let addiu_v0_7: u32 = 0x2402_0007;
        let adjacent_bank = MaterializedPackedBank {
            bank: "boot".to_string(),
            bank_id: 0x42,
            blocks: vec![
                MaterializedPackedBlock {
                    start_va: 0x8000_0400,
                    words: vec![j_self, nop, jr_ra],
                },
                MaterializedPackedBlock {
                    start_va: 0x8000_040c,
                    words: vec![addiu_v0_7, jr_ra, nop],
                },
            ],
        };
        let shards = plan_bank_shards_with_bound(&adjacent_bank, 0, MAX_SHARD_WORDS).unwrap();
        assert_eq!(shards.len(), 2);
        assert!(
            shards[0].source.contains("delay: 0x8000040C: Addiu"),
            "severed block-end transfer must borrow the adjacent successor's first word:\n{}",
            shards[0].source
        );
        assert!(
            !shards[0].source.contains("has no admitted delay slot"),
            "must not emit a missing-slot panic by borrowing own first word"
        );

        // Moving Block B past a 4-byte gap leaves Block A's trailing `jr $ra`
        // without an adjacent successor, which must fail loudly.
        let mut gapped_bank = adjacent_bank;
        gapped_bank.blocks[1].start_va = 0x8000_0410;
        let err = plan_bank_shards_with_bound(&gapped_bank, 0, MAX_SHARD_WORDS)
            .err()
            .expect("gapped severed transfer must be rejected");
        assert!(
            err.contains("MissingArchitecturalDelayWord"),
            "unexpected error for gapped severed transfer: {err}"
        );
    }

    #[test]
    fn synthesize_flat_text_recipes_for_arenas_assigns_connected_arena_end() {
        let mk = |rom_start: u32, len: u32, load_start: u32| OverlayLoadMappingV1 {
            schema: fn64_discover::overlay_load_mapping::OVERLAY_LOAD_MAPPING_SCHEMA_V1.to_string(),
            descriptor_rom_offset: 0x100,
            rom_start,
            rom_end: rom_start + len,
            load_start: Some(load_start),
            allocation_end: None,
            loaded_sha256: "a".repeat(64),
        };
        let mappings = vec![
            mk(0x2000, 0x14000, 0x8010_0000), // ..0x8011_4000
            mk(0x16000, 0x24000, 0x8010_0000), // ..0x8012_4000 (overlaps sub-slot)
            mk(0x3a000, 0x6000, 0x8011_8000), // ..0x8011_e000 (nested inside arena 1)
            mk(0x40000, 0x4000, 0x8020_0000), // ..0x8020_4000 (disjoint arena 2)
        ];
        let recipes = synthesize_flat_text_recipes_for_arenas(&mappings).unwrap();
        assert_eq!(recipes.len(), 4);
        assert_eq!(recipes[0].bss_end, 0x8012_4000);
        assert_eq!(recipes[1].bss_end, 0x8012_4000);
        assert_eq!(recipes[2].bss_end, 0x8012_4000);
        assert_eq!(recipes[3].bss_end, 0x8020_4000);
    }

    #[test]
    fn plan_bank_shards_split_across_trailing_control_pair_matches_unsplit() {
        let nop: u32 = 0x0000_0000;
        let jr_ra: u32 = 0x03e0_0008;
        let mut words = vec![nop; MAX_SHARD_WORDS - 1];
        words.push(jr_ra);
        words.push(jr_ra);
        let test_bank = MaterializedPackedBank {
            bank: "boot".to_string(),
            bank_id: 0x77,
            blocks: vec![MaterializedPackedBlock {
                start_va: 0x8000_0400,
                words,
            }],
        };

        // Unsplit (single shard) and split (2,048 + 1 words cutting right
        // between the two `jr $ra` words) must both succeed and emit the same
        // loud trap on the trailing word, which has no slot of its own.
        let unsplit =
            plan_bank_shards_with_bound(&test_bank, 0, MAX_SHARD_WORDS + 8).unwrap();
        assert_eq!(unsplit.len(), 1);
        let split = plan_bank_shards_with_bound(&test_bank, 0, MAX_SHARD_WORDS).unwrap();
        assert_eq!(split.len(), 2);
        let expected_trap = format!(
            "control transfer at {:#010X} has no admitted delay slot",
            0x8000_0400u32 + (MAX_SHARD_WORDS as u32) * 4
        );
        assert!(unsplit[0].source.contains(&expected_trap));
        assert!(split[1].source.contains(&expected_trap));
    }

    #[test]
    fn recover_gate_overlay_recipes_keeps_overlapping_bss_refuses_conflicts_and_normalizes_v64() {
        use fn64_discover::overlay_regions::{
            CandidateRecord, CandidateTable, DestinationFieldSemantics, SourceEndSemantics,
            TableAdmission,
        };

        let put = |buf: &mut [u8], off: usize, val: u32| {
            buf[off..off + 4].copy_from_slice(&val.to_be_bytes());
        };
        let make_admission = |table: CandidateTable| TableAdmission {
            mapped_regions: table.records.len() as u32,
            region_deltas: table
                .records
                .iter()
                .map(|r| Some((r.vram_dest.wrapping_sub(r.rom_start), r.vram_dest)))
                .collect(),
            table,
            admitted: true,
        };

        // 1. Two admitted 9-word section tables with disjoint loaded images and
        //    overlapping BSS keep each table's own write extent. Contradictory
        //    bounds for one image must fail loudly and NEVER degrade to
        //    load-only flat text.
        let mut rom = vec![0u8; 0x8000];
        let write_recipe = |buf: &mut [u8],
                            off: usize,
                            rom_start: u32,
                            rom_end: u32,
                            load: u32,
                            bss_end: u32| {
            let load_end = load + (rom_end - rom_start);
            let words = [
                rom_start, rom_end, load, load, load_end, load_end, load_end, load_end, bss_end,
            ];
            for (i, w) in words.iter().enumerate() {
                put(buf, off + i * 4, *w);
            }
        };
        write_recipe(&mut rom, 0x100, 0x2000, 0x3000, 0x8010_0000, 0x8010_4000);
        write_recipe(&mut rom, 0x200, 0x3000, 0x4000, 0x8010_2000, 0x8010_5000);
        let mk_section_table = |offset: u32, rom_start: u32, rom_end: u32, vram_dest: u32| {
            CandidateTable {
                table_rom_offset: offset,
                record_stride: 0x24,
                field_rom_start: 0,
                field_rom_end: 4,
                field_vram_dest: 8,
                source_end_field: SourceEndSemantics::ExclusiveEnd,
                destination_field: DestinationFieldSemantics::Start,
                records: vec![CandidateRecord {
                    rom_start,
                    rom_end,
                    vram_dest,
                }],
            }
        };
        let t1 = mk_section_table(0x100, 0x2000, 0x3000, 0x8010_0000);
        let t2 = mk_section_table(0x200, 0x3000, 0x4000, 0x8010_2000);
        write_recipe(&mut rom, 0x300, 0x2000, 0x3000, 0x8010_0000, 0x8010_4004);
        let t1_other_bss = mk_section_table(0x300, 0x2000, 0x3000, 0x8010_0000);
        let recovery_of = |tables: [CandidateTable; 2]| OverlayRecovery {
            config: SearchConfig::aki_family(),
            delta_config: DeltaVoteConfig::default(),
            min_mapped_regions: 1,
            candidate_tables: tables.to_vec(),
            admissions: tables.map(make_admission).to_vec(),
        };
        let bank_a = PhysicalBank {
            decoded: None,
            bank: "recovered_overlay_0".to_string(),
            rom_start: 0x2000,
            rom_end: 0x3000,
            va_start: 0x8010_0000,
            va_end: 0x8010_1000,
        };
        let bank_b = PhysicalBank {
            decoded: None,
            bank: "recovered_overlay_1".to_string(),
            rom_start: 0x3000,
            rom_end: 0x4000,
            va_start: 0x8010_2000,
            va_end: 0x8010_3000,
        };
        let combined = recover_gate_overlay_recipes(
            &rom,
            &recovery_of([t1.clone(), t2]),
            &[&bank_a, &bank_b],
        )
        .expect("same-KSEG overlapping write extents are per-generation");
        assert!(matches!(
            combined.source,
            GateOverlayRecipeSource::AdmittedSectionRecipes
        ));
        assert_eq!(
            combined.recipes.iter().map(|r| r.bss_end).collect::<Vec<_>>(),
            [0x8010_4000, 0x8010_5000]
        );
        let err = recover_gate_overlay_recipes(&rom, &recovery_of([t1, t1_other_bss]), &[&bank_a])
            .expect_err("contradictory section recipes must not degrade to flat text");
        assert!(
            err.contains(
                "NoUniqueAdmittedTable { admitted: 2, refusal: ConflictingSectionBounds }"
            ),
            "unexpected error for contradictory section recipes: {err}"
        );

        // 2. Byte-swapped `.v64` ROM bytes normalized via `fn64_discover::normalize`
        //    must recover identical load-only arena recipes as `.z64`, while raw
        //    unnormalized `.v64` bytes fail descriptor verification.
        let mut z64 = vec![0u8; 0x6000];
        put(&mut z64, 0, 0x8037_1240);
        put(&mut z64, 8, 0x8000_0400);
        // Load-only 3-word records (`InvalidRangeRelations` for 9-word recipe).
        put(&mut z64, 0x1000, 0x2000);
        put(&mut z64, 0x1004, 0x3000);
        put(&mut z64, 0x1008, 0x8010_0000);
        put(&mut z64, 0x1010, 0x3000);
        put(&mut z64, 0x1014, 0x4000);
        put(&mut z64, 0x1018, 0x8010_0800);
        let load_only_table = CandidateTable {
            table_rom_offset: 0x1000,
            record_stride: 0x10,
            field_rom_start: 0,
            field_rom_end: 4,
            field_vram_dest: 8,
            source_end_field: SourceEndSemantics::ExclusiveEnd,
            destination_field: DestinationFieldSemantics::Start,
            records: vec![
                CandidateRecord {
                    rom_start: 0x2000,
                    rom_end: 0x3000,
                    vram_dest: 0x8010_0000,
                },
                CandidateRecord {
                    rom_start: 0x3000,
                    rom_end: 0x4000,
                    vram_dest: 0x8010_0800,
                },
            ],
        };
        let load_only_recovery = OverlayRecovery {
            config: SearchConfig::aki_family(),
            delta_config: DeltaVoteConfig::default(),
            min_mapped_regions: 1,
            candidate_tables: vec![load_only_table.clone()],
            admissions: vec![make_admission(load_only_table)],
        };
        let mut v64 = z64.clone();
        for pair in v64.chunks_exact_mut(2) {
            pair.swap(0, 1);
        }
        let normalized_v64 = fn64_discover::normalize(&v64).unwrap();
        let bank_c = PhysicalBank {
            decoded: None,
            bank: "recovered_overlay_1".to_string(),
            rom_start: 0x3000,
            rom_end: 0x4000,
            va_start: 0x8010_0800,
            va_end: 0x8010_1800,
        };
        let from_z64 =
            recover_gate_overlay_recipes(&z64, &load_only_recovery, &[&bank_a, &bank_c]).unwrap();
        let from_v64 = recover_gate_overlay_recipes(
            &normalized_v64.bytes,
            &load_only_recovery,
            &[&bank_a, &bank_c],
        )
        .unwrap();
        assert_eq!(from_z64.recipes, from_v64.recipes);
        assert_eq!(from_v64.source, GateOverlayRecipeSource::LoadOnlyFallback);
        assert_eq!(from_v64.recipes[0].bss_end, 0x8010_1800);
        assert_eq!(from_v64.recipes[1].bss_end, 0x8010_1800);
        let AdmittedOverlayArenas::Bounded(load_only_arenas) =
            admitted_load_only_arenas(&normalized_v64.bytes, &load_only_recovery)
        else {
            panic!("a load-only table with a destination per record bounds every admitted arena");
        };
        assert_eq!(load_only_arenas.len(), 2);
        assert!(load_only_arenas.iter().all(|arena| arena.bss_end == 0x8010_1800));

        // An admitted record discovery never composed still loads at runtime,
        // so its arena must bound boot-capture banks too.
        let mut with_uncomposed = z64.clone();
        put(&mut with_uncomposed, 0x1020, 0x4000);
        put(&mut with_uncomposed, 0x1024, 0x4800);
        put(&mut with_uncomposed, 0x1028, 0x8020_0000);
        let mut uncomposed_table = load_only_recovery.candidate_tables[0].clone();
        uncomposed_table.records.push(CandidateRecord {
            rom_start: 0x4000,
            rom_end: 0x4800,
            vram_dest: 0x8020_0000,
        });
        let uncomposed_recovery = OverlayRecovery {
            candidate_tables: vec![uncomposed_table.clone()],
            admissions: vec![make_admission(uncomposed_table)],
            ..load_only_recovery.clone()
        };
        let recovered =
            recover_gate_overlay_recipes(&with_uncomposed, &uncomposed_recovery, &[&bank_a, &bank_c])
                .unwrap();
        assert_eq!(recovered.recipes.len(), 2);
        let AdmittedOverlayArenas::Bounded(arenas) =
            admitted_load_only_arenas(&with_uncomposed, &uncomposed_recovery)
        else {
            panic!("every admitted record proves a destination");
        };
        assert_eq!(arenas.len(), 3);
        assert!(matches!(
            admitted_overlay_span_conflict_v1(&arenas, 0x8020_0100, 0x8020_0200),
            Some(ResidentSpanConflictV1::AliasesAdmittedOverlay(recipe)) if recipe.rom_start == 0x4000
        ));
        assert_eq!(admitted_overlay_span_conflict_v1(&arenas, 0x8030_0000, 0x8030_0100), None);

        // A record delta_vote linked away from its descriptor destination may
        // load at either address, so the admitted arenas are unbounded.
        let mut contradicted_recovery = uncomposed_recovery.clone();
        contradicted_recovery.admissions[0].region_deltas[2] =
            Some((0x8030_0000u32.wrapping_sub(0x4000), 0x8030_0000));
        assert_eq!(
            admitted_load_only_arenas(&with_uncomposed, &contradicted_recovery),
            AdmittedOverlayArenas::Unbounded
        );
        let mut short_deltas = uncomposed_recovery.clone();
        short_deltas.admissions[0].region_deltas.pop();
        assert_eq!(
            admitted_load_only_arenas(&with_uncomposed, &short_deltas),
            AdmittedOverlayArenas::Unbounded
        );
        let mut open_record = uncomposed_recovery.clone();
        open_record.admissions[0].region_deltas[2] = None;
        assert!(matches!(
            admitted_load_only_arenas(&with_uncomposed, &open_record),
            AdmittedOverlayArenas::Bounded(arenas) if arenas.len() == 3
        ));
        assert!(
            recover_gate_overlay_recipes(&v64, &load_only_recovery, &[&bank_a, &bank_c]).is_err(),
            "unnormalized .v64 bytes must fail big-endian descriptor verification"
        );
    }

    #[test]
    fn collect_whole_rom_block_pack_skips_unreached_overlay_and_rejects_empty_boot() {
        use fn64_discover::facts::{
            function_entry_subject, BankAddr, CandidateDetector, Fact, FunctionEntryEvidence,
            ProloguePattern, ProofState, RomAddressSpace,
        };

        let mut raw = vec![0u8; 0x5000];
        // Valid big-endian `.z64` header with boot entry `0x8000_0400`.
        raw[0..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        raw[8..12].copy_from_slice(&0x8000_0400u32.to_be_bytes());
        let write_fn = |buf: &mut [u8], rom_off: usize| {
            // `addiu $v0, $zero, 1; jr $ra; nop`
            buf[rom_off..rom_off + 4].copy_from_slice(&0x2402_0001u32.to_be_bytes());
            buf[rom_off + 4..rom_off + 8].copy_from_slice(&0x03e0_0008u32.to_be_bytes());
            buf[rom_off + 8..rom_off + 12].copy_from_slice(&0x0000_0000u32.to_be_bytes());
        };
        write_fn(&mut raw, 0x1000); // boot @ 0x8000_0400
        write_fn(&mut raw, 0x3000); // overlay_z @ 0x8020_0000
        let rom = fn64_discover::normalize(&raw).unwrap();

        let make_facts = |proven_entries: &[(&str, u32)]| {
            let mut facts = FactDb::new();
            for (bank, rom_start, rom_end, va_start, va_end) in [
                (BOOT_BANK, 0x1000u32, 0x2000u32, 0x8000_0400u32, 0x8000_1400u32),
                ("overlay_a", 0x2000, 0x3000, 0x8010_0000, 0x8010_1000),
                ("overlay_z", 0x3000, 0x4000, 0x8020_0000, 0x8020_1000),
            ] {
                let mapping = facts.insert(Fact::RomMapping {
                    bank: bank.to_string(),
                    rom_space: RomAddressSpace::Physical,
                    rom_start,
                    rom_end,
                    va_start,
                    va_end,
                });
                facts
                    .conclude(
                        format!("bank:{bank}"),
                        ProofState::Proven,
                        vec![mapping],
                        "synthetic_test_mapping",
                    )
                    .unwrap();
            }
            for &(bank, entry) in proven_entries {
                let target = BankAddr::new(bank, entry);
                let claim = facts.insert(Fact::FunctionEntryClaim {
                    target: target.clone(),
                    detector: CandidateDetector::ProloguePattern,
                    evidence: FunctionEntryEvidence::Prologue {
                        stack_adjust: target.clone(),
                        frame_size: 16,
                        pattern: ProloguePattern::LeafWithMatchedRestore,
                        corroborating_site: BankAddr::new(bank, entry + 4),
                    },
                    proposed_state: ProofState::Proven,
                });
                facts
                    .conclude(
                        function_entry_subject(&target),
                        ProofState::Proven,
                        vec![claim],
                        "synthetic_test_entry",
                    )
                    .unwrap();
            }
            facts
        };

        let facts = make_facts(&[(BOOT_BANK, 0x8000_0400), ("overlay_z", 0x8020_0000)]);

        // Deliberately pass snapshots out of alphabetical order so the test
        // also proves `emitted_bank_snapshot_indices` stays aligned after sort.
        let boot_roots = [0x8000_0400u32];
        let empty_roots: [u32; 0] = [];
        let overlay_z_roots = [0x8020_0000u32];
        let inputs = vec![
            MaterializedBankInput {
                bank: "overlay_z",
                va_start: 0x8020_0000,
                bytes: &rom.bytes[0x3000..0x4000],
                seed_roots: &overlay_z_roots,
            },
            MaterializedBankInput {
                bank: "overlay_a",
                va_start: 0x8010_0000,
                bytes: &rom.bytes[0x2000..0x3000],
                seed_roots: &empty_roots,
            },
            MaterializedBankInput {
                bank: BOOT_BANK,
                va_start: 0x8000_0400,
                bytes: &rom.bytes[0x1000..0x2000],
                seed_roots: &boot_roots,
            },
        ];
        let composed = compose_materialized_banks_validated_v2_with_limits(
            &rom,
            &facts,
            &inputs,
            MultiBankCompositionLimits::default(),
        )
        .unwrap();
        let collected =
            collect_whole_rom_block_pack(&composed, &rom, BOOT_BANK, Default::default()).unwrap();
        let emitted_names: Vec<&str> = collected
            .whole_pack
            .banks
            .iter()
            .map(|bank| bank.bank.as_str())
            .collect();
        assert_eq!(emitted_names, vec![BOOT_BANK, "overlay_z"]);
        assert_eq!(collected.unreached_overlay_banks, vec!["overlay_a"]);
        assert_eq!(
            collected.emitted_bank_snapshot_indices.len(),
            collected.whole_pack.banks.len()
        );
        for (&snapshot_index, packed_bank) in collected
            .emitted_bank_snapshot_indices
            .iter()
            .zip(collected.whole_pack.banks.iter())
        {
            assert_eq!(
                composed.snapshots()[snapshot_index].banks[0].input.bank,
                packed_bank.bank
            );
        }

        // `BOOT_BANK` returning `NoProvenBlocks` must remain strictly fatal.
        let empty_boot_facts = make_facts(&[("overlay_z", 0x8020_0000)]);
        let empty_boot_inputs = vec![
            MaterializedBankInput {
                bank: BOOT_BANK,
                va_start: 0x8000_0400,
                bytes: &rom.bytes[0x1000..0x2000],
                seed_roots: &empty_roots,
            },
            MaterializedBankInput {
                bank: "overlay_z",
                va_start: 0x8020_0000,
                bytes: &rom.bytes[0x3000..0x4000],
                seed_roots: &overlay_z_roots,
            },
        ];
        let empty_boot_composed = compose_materialized_banks_validated_v2_with_limits(
            &rom,
            &empty_boot_facts,
            &empty_boot_inputs,
            MultiBankCompositionLimits::default(),
        )
        .unwrap();
        let err = collect_whole_rom_block_pack(
            &empty_boot_composed,
            &rom,
            BOOT_BANK,
            Default::default(),
        )
        .err()
        .expect("empty boot bank must fail loudly");
        assert!(
            err.contains("NoProvenBlocks"),
            "unexpected error for empty boot bank: {err}"
        );
    }

    #[test]
    fn synthetic_compressed_loader_ingests_boot_capture_receipt_and_emits_zero_unsupported_shards()
    {
        use fn64_discover::boot_capture::{
            run_deterministic_boot_capture, verify_two_run_boot_capture, BootCaptureConfigV1,
            BootCaptureError, BootCaptureRunSnapshotV1,
        };
        use fn64_discover::closure::DestinationReason;
        use fn64_discover::facts::{
            function_entry_subject, BankAddr, CandidateDetector, Fact, FunctionEntryEvidence,
            ProofState, RomAddressSpace,
        };

        const XOR_KEY: u8 = 0x5a;
        let put = |buf: &mut [u8], off: usize, word: u32| {
            buf[off..off + 4].copy_from_slice(&word.to_be_bytes());
        };

        // Compressed payload decoded at runtime into RDRAM `0x8020_0000`:
        //   0x8020_0000: addiu $v0, $zero, 42
        //   0x8020_0004: beq   $v0, $zero, +2 -> 0x8020_0010
        //   0x8020_0008: nop
        //   0x8020_000c: addiu $v0, $v0, 1
        //   0x8020_0010: jr    $ra
        //   0x8020_0014: nop
        let payload_words: [u32; 6] = [
            0x2402_002a,
            0x1040_0002,
            0x0000_0000,
            0x2442_0001,
            0x03e0_0008,
            0x0000_0000,
        ];
        let payload_bytes: Vec<u8> = payload_words
            .iter()
            .flat_map(|word| word.to_be_bytes())
            .collect();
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

        let boot_words: [u32; 22] = [
            0x27bd_fff0, // addiu $sp, $sp, -16
            0xafbf_000c, // sw    $ra, 12($sp)
            0x3c04_b000, // lui   $a0, 0xb000
            0x3484_2000, // ori   $a0, $a0, 0x2000
            0x3c05_8020, // lui   $a1, 0x8020
            0x9088_0000, // loop: lbu $t0, 0($a0)
            0x1100_000a, // beq   $t0, $zero, done (0x8000_0444)
            0x0000_0000, // nop
            0x9089_0001, // lbu   $t1, 1($a0)
            0x3929_005a, // xori  $t1, $t1, 0x005a
            0x2484_0004, // addiu $a0, $a0, 4
            0xa0a9_0000, // inner: sb $t1, 0($a1)
            0x2508_ffff, // addiu $t0, $t0, -1
            0x1500_fffd, // bne   $t0, $zero, inner
            0x24a5_0001, // addiu $a1, $a1, 1
            0x0800_0105, // j     0x8000_0414 (loop)
            0x0000_0000, // nop
            0xbcb0_fffc, // done: cache 0x10, -4($a1)
            0x8fbf_000c, // lw    $ra, 12($sp)
            0x27bd_0010, // addiu $sp, $sp, 16
            0x0808_0000, // j     0x8020_0000
            0x0000_0000, // nop
        ];

        let mut raw = vec![0u8; 0x3000];
        put(&mut raw, 0x00, 0x8037_1240);
        put(&mut raw, 0x08, 0x8000_0400);
        for (index, &word) in boot_words.iter().enumerate() {
            put(&mut raw, 0x1000 + index * 4, word);
        }
        raw[0x2000..0x2000 + compressed.len()].copy_from_slice(&compressed);

        // (a) Negative baseline: static discovery alone leaves `0x8020_0000`
        //     outside all mappings (`OutsideAllMappings`).
        let auto = fn64_discover::run_discovery_auto(&raw).unwrap();
        assert!(
            auto.facts.proven_bank_images().is_empty(),
            "synthetic zero-IPL3 fixture has no statically proven overlay mapping"
        );
        let _selected_strategy = auto.selected;
        let rom = auto.rom;

        let make_boot_facts = || {
            let mut facts = FactDb::new();
            let mapping = facts.insert(Fact::RomMapping {
                bank: BOOT_BANK.to_owned(),
                rom_space: RomAddressSpace::Physical,
                rom_start: 0x1000,
                rom_end: 0x2000,
                va_start: 0x8000_0400,
                va_end: 0x8000_1400,
            });
            facts
                .conclude(
                    format!("bank:{BOOT_BANK}"),
                    ProofState::Proven,
                    vec![mapping],
                    "synthetic_boot_mapping",
                )
                .unwrap();
            let entry = BankAddr::new(BOOT_BANK, 0x8000_0400);
            let claim = facts.insert(Fact::FunctionEntryClaim {
                target: entry.clone(),
                detector: CandidateDetector::HardwareEntrypoint,
                evidence: FunctionEntryEvidence::RomHeaderEntrypoint,
                proposed_state: ProofState::Proven,
            });
            facts
                .conclude(
                    function_entry_subject(&entry),
                    ProofState::Proven,
                    vec![mapping, claim],
                    "synthetic_boot_entry",
                )
                .unwrap();
            facts
        };

        let baseline = prepare_rom_recompile(
            &rom,
            fn64_discover::DiscoveryOutcome::BootBankOnly {
                facts: make_boot_facts(),
            },
            None,
        )
        .unwrap();
        assert_eq!(baseline.board.unsupported, 1);
        assert_eq!(
            baseline
                .unsupported_reasons
                .by_reason
                .get("outside_all_mappings"),
            Some(&1)
        );
        assert!(
            !baseline.unsupported_reasons.by_edge_kind.is_empty(),
            "blocking unsupported destination must record incoming edge kind"
        );
        let baseline_classified = classified_destinations(baseline.composed.snapshots());
        assert!(baseline_classified.iter().any(|dest| {
            dest.va == 0x8020_0000 && dest.reason == DestinationReason::OutsideAllMappings
        }));

        // (b) Two-run deterministic boot capture produces a bit-exact SHA-256 receipt.
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(2_048),
        )
        .unwrap();
        assert_eq!(receipt.deterministic_runs, 2);
        assert_eq!(receipt.banks.len(), 1);
        assert_eq!(receipt.banks[0].va_start, 0x8020_0000);
        assert_eq!(receipt.banks[0].bytes, payload_bytes);

        // (c) Negative control: mutating 1 byte between Run 1 and Run 2 fails loudly.
        let run1 = BootCaptureRunSnapshotV1 {
            normalized_rom_sha256: receipt.normalized_rom_sha256.clone(),
            instruction_budget: receipt.instruction_budget,
            retired_instructions: receipt.retired_instructions,
            rsp_launch_policy: receipt.rsp_launch_policy,
            rsp_modeled_tasks: receipt.rsp_modeled_tasks,
            input_schedule: receipt.input_schedule,
            vi_cadence: receipt.vi_cadence,
            superseded_banks: receipt.superseded_banks,
            banks: receipt.banks.clone(),
        };
        let mut run2 = run1.clone();
        run2.banks[0].bytes[0] ^= 0x01;
        run2.banks[0].bytes_sha256 = sha256_hex(&run2.banks[0].bytes);
        assert!(matches!(
            verify_two_run_boot_capture(&run1, &run2),
            Err(BootCaptureError::NonDeterministicCapture { .. })
        ));

        // Round-trip through receipt file loader (`FN64_BOOT_CAPTURE_RECEIPT` seam).
        let temp = TempDirGuard::create(&std::env::temp_dir(), "fn64-boot-capture-gate").unwrap();
        let receipt_path = temp.path().join("boot_capture_receipt.json");
        std::fs::write(
            &receipt_path,
            serde_json::to_string_pretty(&receipt).unwrap(),
        )
        .unwrap();
        let loaded = load_validated_boot_capture_receipt(
            receipt_path.to_str().unwrap(),
            &rom,
        )
        .unwrap();
        assert_eq!(loaded, receipt);
        // A stop-policy receipt and cold discovery both model zero RSP tasks.
        assert_eq!(
            serde_json::to_value(report_input(None)).unwrap(),
            serde_json::json!(["cold", 0])
        );
        assert_eq!(
            serde_json::to_value(report_input(Some(&loaded))).unwrap(),
            serde_json::json!(["capture", 0])
        );

        // Tampered receipt file must be rejected loudly.
        let mut tampered = receipt.clone();
        tampered.banks[0].bytes[0] ^= 0xff;
        let tampered_path = temp.path().join("tampered_receipt.json");
        std::fs::write(
            &tampered_path,
            serde_json::to_string_pretty(&tampered).unwrap(),
        )
        .unwrap();
        assert!(load_validated_boot_capture_receipt(tampered_path.to_str().unwrap(), &rom).is_err());

        // A self-consistent forgery must fail before any cache or bank escapes.
        tampered.banks[0].bytes_sha256 = sha256_hex(&tampered.banks[0].bytes);
        validate_boot_capture_receipt(&tampered, &rom).unwrap();
        let mut facts = make_boot_facts();
        let original_images = facts.proven_bank_images();
        assert!(matches!(
            admit_boot_capture_with_pi_generations_and_cache(&rom, &mut facts, &tampered),
            Err(BootCaptureError::RederivationMismatch { .. })
        ));
        assert_eq!(facts.proven_bank_images(), original_images);

        // (d) Multi-bank composition + V3 block packing + shard & driver Rust codegen
        //     succeeds with `0` unsupported destinations!
        let prepared = prepare_rom_recompile(
            &rom,
            fn64_discover::DiscoveryOutcome::BootBankOnly {
                facts: make_boot_facts(),
            },
            Some(&loaded),
        )
        .unwrap();
        assert_eq!(prepared.composed_bank_count, 2);
        assert_eq!(prepared.whole_pack.schema_version, BLOCK_PACK_SCHEMA_V3);
        assert_eq!(
            prepared.board.unsupported, 0,
            "captured bank at 0x8020_0000 must discharge the unsupported destination"
        );
        assert!(prepared.unsupported_reasons.is_empty());
        assert_eq!(prepared.materialized.len(), 2);
        assert!(!prepared.pack_json_bytes().unwrap().is_empty());

        let mut all_shards = Vec::new();
        for (bank_index, bank) in prepared.materialized.iter().enumerate() {
            let shards = plan_bank_shards(bank, bank_index).unwrap();
            assert!(!shards.is_empty());
            all_shards.extend(shards);
        }
        let units = plan_compile_units(&all_shards);
        assert!(!units.is_empty());
        for unit in &units {
            let shard_rust = render_shard_source(unit, &all_shards);
            assert!(shard_rust.contains("pub fn run_rom_bank_"));
        }
        let driver_rust = render_driver_source(&units, &all_shards, &prepared.materialized);
        assert!(driver_rust.contains("0x80000400"));
        assert!(driver_rust.contains("0x80200000"));

        // (e) `DiscoveryOutcome::RecoveredOverlays` with only `boot` proven
        //     (`has_overlay_banks == false`) admits a boot-capture receipt
        //     via the single-pass composition path. With a proven overlay
        //     bank the receipt is no longer refused outright: it reaches the
        //     catalog-bound overlay path, which this fixture cannot satisfy
        //     (no descriptor table), so it must still fail closed there.
        let search = SearchConfig::aki_family();
        let empty_recovery = recover_overlay_regions(
            &rom.bytes,
            &search,
            &DeltaVoteConfig::default(),
            search.min_records,
        );
        let boot_only_overlay_strategy = prepare_rom_recompile(
            &rom,
            fn64_discover::DiscoveryOutcome::RecoveredOverlays {
                facts: make_boot_facts(),
                recovery: Box::new(empty_recovery.clone()),
                supplementary_pi_dma: None,
            },
            Some(&loaded),
        )
        .expect("RecoveredOverlays without proven overlay banks must admit boot-capture receipt");
        assert_eq!(boot_only_overlay_strategy.composed_bank_count, 2);
        assert_eq!(boot_only_overlay_strategy.board.unsupported, 0);

        let mut facts_with_overlay = make_boot_facts();
        let overlay_mapping = facts_with_overlay.insert(Fact::RomMapping {
            bank: "overlay_0".to_string(),
            rom_space: RomAddressSpace::Physical,
            rom_start: 0x2000,
            rom_end: 0x3000,
            va_start: 0x8030_0000,
            va_end: 0x8030_1000,
        });
        facts_with_overlay
            .conclude(
                "bank:overlay_0",
                ProofState::Proven,
                vec![overlay_mapping],
                "synthetic_overlay_mapping",
            )
            .unwrap();
        let err = prepare_rom_recompile(
            &rom,
            fn64_discover::DiscoveryOutcome::RecoveredOverlays {
                facts: facts_with_overlay,
                recovery: Box::new(empty_recovery),
                supplementary_pi_dma: None,
            },
            Some(&loaded),
        )
        .err()
        .expect("an overlay bank without a descriptor table must fail closed");
        assert!(
            err.contains("re-deriving overlay recovery") || err.contains("overlay load recipes"),
            "unexpected error for RecoveredOverlays with proven overlay banks: {err}"
        );
    }

    #[test]
    fn prepare_rom_recompile_reuses_overlay_recovery_without_duplicate_scan_and_preserves_shards() {
        use fn64_discover::facts::{
            function_entry_subject, BankAddr, CandidateDetector, Fact, FunctionEntryEvidence,
            ProofState, RomAddressSpace,
        };
        use fn64_discover::{
            run_discovery_auto_with_options_detailed, AutoDiscoveryLimits, AutoDiscoveryOptions,
            MAX_AUTO_DISCOVERY_CANDIDATE_CONCURRENCY,
        };

        let put = |buf: &mut [u8], off: usize, word: u32| {
            buf[off..off + 4].copy_from_slice(&word.to_be_bytes());
        };
        let jal = |target: u32| 0x0c00_0000 | ((target >> 2) & 0x03ff_ffff);

        // Synthetic AKI-family 9-word overlay ROM:
        // - boot bank at ROM 0x1000..0x2000 -> VA 0x8000_0400 calling overlay_0 (0x8010_0000)
        // - 9-word descriptor table at ROM 0x2000 (stride 0x24, 2 overlays)
        // - overlay_0 at ROM 0x4000..0x5000 -> VA 0x8010_0000 (text 0x8010_0000..0x8010_0800, data 0x8010_0800..0x8010_1000, bss ..0x8010_1400)
        // - overlay_1 at ROM 0x5000..0x6000 -> VA 0x8010_0000 (same slot, mutually exclusive)
        let mut z64 = vec![0u8; 0x8000];
        put(&mut z64, 0x00, 0x8037_1240);
        put(&mut z64, 0x08, 0x8000_0400);

        // Boot function at 0x8000_0400: jal 0x8010_0000; nop; jr $ra; nop
        put(&mut z64, 0x1000, 0x27bd_ffe8); // addiu $sp, $sp, -24
        put(&mut z64, 0x1004, 0xafbf_0014); // sw $ra, 20($sp)
        put(&mut z64, 0x1008, jal(0x8010_0000));
        put(&mut z64, 0x100c, 0x0000_0000); // nop
        put(&mut z64, 0x1010, 0x8fbf_0014); // lw $ra, 20($sp)
        put(&mut z64, 0x1014, 0x03e0_0008); // jr $ra
        put(&mut z64, 0x1018, 0x27bd_0018); // addiu $sp, $sp, 24

        let write_overlay =
            |buf: &mut [u8], table_off: usize, rom_start: u32, vram: u32, tag: u16| {
                let rom_end = rom_start + 0x1000;
                let text_start = vram;
                let text_end = vram + 0x800;
                let data_start = text_end;
                let data_end = vram + 0x1000;
                let bss_start = data_end;
                let bss_end = data_end + 0x400;
                let words = [
                    rom_start, rom_end, vram, text_start, text_end, data_start, data_end,
                    bss_start, bss_end,
                ];
                for (i, w) in words.iter().enumerate() {
                    put(buf, table_off + i * 4, *w);
                }
                // Delta-admissible overlay code with real prologues and returns.
                let base = rom_start as usize;
                put(buf, base, jal(vram + 0x40));
                put(buf, base + 4, 0x0000_0000);
                put(buf, base + 8, jal(vram + 0x90));
                put(buf, base + 12, 0x0000_0000);
                put(buf, base + 16, jal(vram + 0x100));
                put(buf, base + 20, 0x0000_0000);
                put(buf, base + 24, 0x03e0_0008);
                put(buf, base + 28, 0x2402_0000 | u32::from(tag)); // addiu $v0, $zero, tag
                for off in [0x20usize, 0x24, 0x28, 0x2c] {
                    put(buf, base + off, 0x3c04_0000 | (vram >> 16));
                }
                for fn_off in [0x40usize, 0x90, 0x100] {
                    put(buf, base + fn_off, 0x27bd_ffe0);
                    put(buf, base + fn_off + 4, 0x03e0_0008);
                    put(buf, base + fn_off + 8, 0x27bd_0020);
                }
            };
        write_overlay(&mut z64, 0x2000, 0x4000, 0x8010_0000, 1);
        write_overlay(&mut z64, 0x2024, 0x5000, 0x8010_0000, 2);

        let seed_boot_bank = |facts: &mut FactDb| {
            let mapping = facts.insert(Fact::RomMapping {
                bank: BOOT_BANK.to_owned(),
                rom_space: RomAddressSpace::Physical,
                rom_start: 0x1000,
                rom_end: 0x2000,
                va_start: 0x8000_0400,
                va_end: 0x8000_1400,
            });
            facts
                .conclude(
                    format!("bank:{BOOT_BANK}"),
                    ProofState::Proven,
                    vec![mapping],
                    "synthetic_boot_mapping",
                )
                .unwrap();
            let entry = BankAddr::new(BOOT_BANK, 0x8000_0400);
            let claim = facts.insert(Fact::FunctionEntryClaim {
                target: entry.clone(),
                detector: CandidateDetector::HardwareEntrypoint,
                evidence: FunctionEntryEvidence::RomHeaderEntrypoint,
                proposed_state: ProofState::Proven,
            });
            facts
                .conclude(
                    function_entry_subject(&entry),
                    ProofState::Proven,
                    vec![mapping, claim],
                    "synthetic_boot_entry",
                )
                .unwrap();
        };

        let snapshot_pipeline = |bytes: &[u8], concurrency: usize, fresh_recovery: bool| {
            let detailed = run_discovery_auto_with_options_detailed(
                bytes,
                AutoDiscoveryOptions {
                    limits: AutoDiscoveryLimits::default(),
                    candidate_concurrency: concurrency,
                },
            )
            .expect("synthetic overlay ROM discovers");
            assert_eq!(detailed.selected(), DiscoveryStrategy::RecoveredOverlays);
            let mut outcome = detailed.outcome.clone();
            seed_boot_bank(outcome.facts_mut());
            if fresh_recovery {
                let search = SearchConfig::aki_family();
                let delta_vote = DeltaVoteConfig::default();
                let recomputed = recover_overlay_regions(
                    &detailed.rom.bytes,
                    &search,
                    &delta_vote,
                    search.min_records,
                );
                outcome = fn64_discover::DiscoveryOutcome::RecoveredOverlays {
                    facts: outcome.into_facts(),
                    recovery: Box::new(recomputed),
                    supplementary_pi_dma: None,
                };
            }

            let prepared = prepare_rom_recompile(&detailed.rom, outcome, None)
                .expect("synthetic overlay ROM prepares");
            assert!(prepared.timings.overlay_recovery_reused);
            assert_eq!(prepared.timings.overlay_recovery_secs, 0.0);
            assert!(!prepared.overlay_text.is_empty());

            let resident = prepared
                .materialized
                .iter()
                .find(|bank| bank.bank == prepared.resident)
                .expect("resident bank materialized");
            let plan = overlay_banks::plan(&overlay_banks::OverlayPlanInput {
                rom: &detailed.rom,
                physical: &prepared.physical,
                resident,
                materialized: &prepared.materialized,
                text: &prepared.overlay_text,
            })
            .expect("overlay plan succeeds");
            let shards = plan.emit().expect("overlay plan emits shards");
            let units = plan_compile_units(&shards);
            let mut hasher = Sha256::new();
            for unit in &units {
                let source = render_shard_source(unit, &shards);
                update_len_prefixed(&mut hasher, source.as_bytes());
            }
            let shard_digest = format!("{:x}", hasher.finalize());
            let unit_boundaries: Vec<Vec<usize>> =
                units.iter().map(|u| u.shard_indices.clone()).collect();
            let pack_json = prepared.pack_json_bytes().unwrap();
            let selected = detailed.selected();
            let facts_bytes = serde_json::to_vec(detailed.facts()).unwrap();
            (
                selected,
                detailed.outcomes,
                facts_bytes,
                prepared.overlay_text,
                prepared.board,
                pack_json,
                plan.excluded.clone(),
                plan.image_words(),
                plan.gap_words(),
                unit_boundaries,
                shard_digest,
            )
        };

        let mut v64 = z64.clone();
        for pair in v64.chunks_exact_mut(2) {
            pair.swap(0, 1);
        }
        let mut n64 = z64.clone();
        for word in n64.chunks_exact_mut(4) {
            word.reverse();
        }

        let seq_rederived = snapshot_pipeline(&z64, 1, true);
        let seq_reused = snapshot_pipeline(&z64, 1, false);
        let par_reused_z64 = snapshot_pipeline(&z64, MAX_AUTO_DISCOVERY_CANDIDATE_CONCURRENCY, false);
        let par_reused_v64 = snapshot_pipeline(&v64, MAX_AUTO_DISCOVERY_CANDIDATE_CONCURRENCY, false);
        let par_reused_n64 = snapshot_pipeline(&n64, MAX_AUTO_DISCOVERY_CANDIDATE_CONCURRENCY, false);

        assert_eq!(seq_rederived, seq_reused);
        assert_eq!(seq_rederived, par_reused_z64);
        assert_eq!(seq_rederived, par_reused_v64);
        assert_eq!(seq_rederived, par_reused_n64);
    }

    #[test]
    fn generational_boot_capture_slot_swap_closes_gate_and_isolates_generations() {
        use fn64_discover::boot_capture::{run_deterministic_boot_capture, BootCaptureConfigV1};
        use fn64_discover::facts::{function_entry_subject, BankAddr, CandidateDetector};

        const BOOT_START: u32 = 0x8000_0400;
        const SLOT: u32 = 0x8020_0000;
        let put_u32 = |buf: &mut [u8], off: usize, word: u32| {
            buf[off..off + 4].copy_from_slice(&word.to_be_bytes());
        };
        let pi_load_and_call = |rom_off: u32| -> Vec<u32> {
            vec![
                0x3c08_a460,                      // lui $t0, 0xa460
                0x3c09_0020,                      // lui $t1, 0x0020 (dram)
                0xad09_0000,                      // sw  $t1, 0($t0)
                0x3c09_1000,                      // lui $t1, 0x1000 (cart)
                0x3529_0000 | (rom_off & 0xffff), // ori $t1, $t1, rom_off
                0xad09_0004,                      // sw  $t1, 4($t0)
                0x2409_000b,                      // addiu $t1, $zero, 11 (12 bytes)
                0xad09_000c,                      // sw  $t1, 12($t0)
                0x0c08_0000,                      // jal 0x8020_0000
                0x0000_0000,                      // nop
            ]
        };

        let build_slot_rom = |steps: &[Vec<u32>]| {
            let mut raw = vec![0u8; 0x3000];
            put_u32(&mut raw, 0x00, 0x8037_1240);
            put_u32(&mut raw, 0x08, BOOT_START);
            raw[0x20..0x24].copy_from_slice(b"GENA");
            let mut boot_words = Vec::new();
            for step in steps {
                boot_words.extend_from_slice(step);
            }
            boot_words.push(0x03e0_0008); // jr $ra
            boot_words.push(0x0000_0000); // nop
            for (i, word) in boot_words.iter().enumerate() {
                put_u32(&mut raw, 0x1000 + i * 4, *word);
            }
            // Image A at ROM 0x2000: addiu $v0, $zero, 1; jr $ra; nop
            for (i, word) in [0x2402_0001u32, 0x03e0_0008, 0x0000_0000].iter().enumerate() {
                put_u32(&mut raw, 0x2000 + i * 4, *word);
            }
            // Image B at ROM 0x2100: addiu $v0, $zero, 2; jr $ra; nop
            for (i, word) in [0x2402_0002u32, 0x03e0_0008, 0x0000_0000].iter().enumerate() {
                put_u32(&mut raw, 0x2100 + i * 4, *word);
            }
            fn64_discover::normalize(&raw).unwrap()
        };

        let make_boot_outcome = || {
            let mut facts = FactDb::new();
            let mapping = facts.insert(Fact::RomMapping {
                bank: BOOT_BANK.to_owned(),
                rom_space: RomAddressSpace::Physical,
                rom_start: 0x1000,
                rom_end: 0x2000,
                va_start: BOOT_START,
                va_end: BOOT_START + 0x1000,
            });
            facts
                .conclude(
                    format!("bank:{BOOT_BANK}"),
                    ProofState::Proven,
                    vec![mapping],
                    "synthetic_boot",
                )
                .unwrap();
            let entry = BankAddr::new(BOOT_BANK, BOOT_START);
            let claim = facts.insert(Fact::FunctionEntryClaim {
                target: entry.clone(),
                detector: CandidateDetector::HardwareEntrypoint,
                evidence: FunctionEntryEvidence::RomHeaderEntrypoint,
                proposed_state: ProofState::Proven,
            });
            facts
                .conclude(
                    function_entry_subject(&entry),
                    ProofState::Proven,
                    vec![mapping, claim],
                    "synthetic_boot_entry",
                )
                .unwrap();
            fn64_discover::DiscoveryOutcome::BootBankOnly { facts }
        };

        // 1. Two-generation slot swap: Image A -> Image B at 0x8020_0000.
        let rom = build_slot_rom(&[pi_load_and_call(0x2000), pi_load_and_call(0x2100)]);
        let cold = prepare_rom_recompile(&rom, make_boot_outcome(), None).unwrap();
        assert_eq!(cold.blocking_unsupported, 1);

        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(4_096),
        )
        .unwrap();
        assert!(receipt.is_generational());
        assert_eq!(receipt.superseded_banks, 1);
        assert_eq!(receipt.banks.len(), 2);

        let prepared = prepare_rom_recompile(&rom, make_boot_outcome(), Some(&receipt)).unwrap();
        assert_eq!(prepared.blocking_unsupported, 0);
        assert_eq!(prepared.composed_bank_count, 3);
        assert_eq!(prepared.whole_pack.schema_version, BLOCK_PACK_SCHEMA_V3);
        assert_eq!(prepared.materialized.len(), 3);

        // Each generation materialized its own distinct words under a distinct BankId.
        let g0 = prepared
            .materialized
            .iter()
            .find(|bank| bank.bank == "boot_capture_80200000")
            .unwrap();
        let g1 = prepared
            .materialized
            .iter()
            .find(|bank| bank.bank == "boot_capture_80200000_g1")
            .unwrap();
        assert_ne!(g0.bank_id, g1.bank_id);
        assert_eq!(g0.blocks[0].start_va, SLOT);
        assert_eq!(g1.blocks[0].start_va, SLOT);
        assert_eq!(g0.blocks[0].words, vec![0x2402_0001, 0x03e0_0008, 0x0000_0000]);
        assert_eq!(g1.blocks[0].words, vec![0x2402_0002, 0x03e0_0008, 0x0000_0000]);

        // Sharding and driver generation register all 3 distinct banks cleanly.
        let mut bank_shards = Vec::new();
        for (index, bank) in prepared.materialized.iter().enumerate() {
            bank_shards.push(plan_bank_shards(bank, index).unwrap());
        }
        let flat_shards: Vec<BankShard> = bank_shards.iter().flatten().cloned().collect();
        let units = plan_compile_units(&flat_shards);
        let driver = render_driver_source(&units, &flat_shards, &prepared.materialized);
        assert!(driver.contains("register_run_rom_bank_0"));
        assert!(driver.contains("register_run_rom_bank_1"));
        assert!(driver.contains("register_run_rom_bank_2"));

        // Negative control: tampering with g1 digest or stripping g1 fails preparation.
        let mut stripped = receipt.clone();
        stripped.banks.truncate(1);
        assert!(prepare_rom_recompile(&rom, make_boot_outcome(), Some(&stripped)).is_err());

        // 2. Cleared-afterwards (1 bank, superseded_banks == 1) also closes cleanly.
        let clear = vec![
            0x3c08_8020, // lui $t0, 0x8020
            0xad00_0000, // sw  $zero, 0($t0)
            0xad00_0004, // sw  $zero, 4($t0)
        ];
        let cleared_rom = build_slot_rom(&[pi_load_and_call(0x2000), clear]);
        let cleared_receipt = run_deterministic_boot_capture(
            &cleared_rom,
            BootCaptureConfigV1::stop_at_first_launch(4_096),
        )
        .unwrap();
        assert!(cleared_receipt.is_generational());
        assert_eq!(cleared_receipt.superseded_banks, 1);
        assert_eq!(cleared_receipt.banks.len(), 1);
        let cleared_prepared =
            prepare_rom_recompile(&cleared_rom, make_boot_outcome(), Some(&cleared_receipt))
                .unwrap();
        assert_eq!(cleared_prepared.blocking_unsupported, 0);
        assert_eq!(cleared_prepared.materialized.len(), 2);
    }

    #[test]
    fn title_advance_v1_routes_through_guarded_generation_catalog_and_rejects_unloaded_rdram() {
        use fn64_cpu_runtime::{
            CodeOrigin, GenerationLookupError, GuestPc, Rdram, RDRAM_LEN,
        };
        use fn64_discover::boot_capture::{
            run_deterministic_boot_capture, BootCaptureConfigV1, BootInputScheduleV1,
            BOOT_CAPTURE_RECEIPT_SCHEMA_V2,
        };
        use fn64_discover::facts::{
            function_entry_subject, BankAddr, CandidateDetector, FunctionEntryEvidence,
            MaterializationEvaluatorV1,
        };

        const BOOT_START: u32 = 0x8000_0400;
        const SLOT: u32 = 0x8020_0000;
        let put_u32 = |buf: &mut [u8], off: usize, word: u32| {
            buf[off..off + 4].copy_from_slice(&word.to_be_bytes());
        };

        let mut raw = vec![0u8; 0x3000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, BOOT_START);
        let boot_words: &[u32] = &[
            0x3c10_8010, // lui   $s0, 0x8010
            0x3611_0040, // ori   $s1, $s0, 0x0040
            0x3c12_a480, // lui   $s2, 0xa480
            0x3c08_0104, // lui   $t0, 0x0104
            0x3508_01ff, // ori   $t0, $t0, 0x01ff
            0xae08_0000, // sw    $t0, 0($s0)
            0x3c08_ffff, // lui   $t0, 0xffff
            0x3508_fffe, // ori   $t0, $t0, 0xfffe
            0xae08_0004, // sw    $t0, 4($s0)
            0x2408_0001, // addiu $t0, $zero, 1
            0xae08_003c, // sw    $t0, 0x3c($s0)
            0x3c13_0010, // lui   $s3, 0x0010
            0x3674_0040, // ori   $s4, $s3, 0x0040
            0x3c15_1fc0, // lui   $s5, 0x1fc0
            0x36b5_07c0, // ori   $s5, $s5, 0x07c0
            0xae53_0000, // sw    $s3, 0($s2)
            0xae55_0010, // sw    $s5, 0x10($s2)
            0x2409_0200, // addiu $t1, $zero, 512
            0x1520_ffff, // bne   $t1, $zero, -1
            0x2529_ffff, // addiu $t1, $t1, -1
            0xae54_0000, // sw    $s4, 0($s2)
            0xae55_0004, // sw    $s5, 4($s2)
            0x922a_0003, // lbu   $t2, 3($s1)
            0x240b_0010, // addiu $t3, $zero, 0x10 (START)
            0x154b_fff8, // bne   $t2, $t3, -8
            0x0000_0000, // nop
            0x3c0c_a460, // lui   $t4, 0xa460
            0x3c0d_0020, // lui   $t5, 0x0020
            0xad8d_0000, // sw    $t5, 0($t4)
            0x3c0d_1000, // lui   $t5, 0x1000
            0x35ad_2000, // ori   $t5, $t5, 0x2000
            0xad8d_0004, // sw    $t5, 4($t4)
            0x240d_000b, // addiu $t5, $zero, 11
            0xad8d_000c, // sw    $t5, 0x0c($t4)
            0x0808_0000, // j     0x8020_0000
            0x0000_0000, // nop
        ];
        for (i, &w) in boot_words.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + i * 4, w);
        }
        let payload_words: [u32; 3] = [0x2402_002a, 0x03e0_0008, 0x0000_0000];
        for (i, &w) in payload_words.iter().enumerate() {
            put_u32(&mut raw, 0x2000 + i * 4, w);
        }
        let rom = fn64_discover::normalize(&raw).unwrap();

        let make_boot_outcome = || {
            let mut facts = FactDb::new();
            let mapping = facts.insert(Fact::RomMapping {
                bank: BOOT_BANK.to_owned(),
                rom_space: RomAddressSpace::Physical,
                rom_start: 0x1000,
                rom_end: 0x2000,
                va_start: BOOT_START,
                va_end: BOOT_START + 0x1000,
            });
            facts
                .conclude(
                    format!("bank:{BOOT_BANK}"),
                    ProofState::Proven,
                    vec![mapping],
                    "synthetic_boot",
                )
                .unwrap();
            let entry = BankAddr::new(BOOT_BANK, BOOT_START);
            let claim = facts.insert(Fact::FunctionEntryClaim {
                target: entry.clone(),
                detector: CandidateDetector::HardwareEntrypoint,
                evidence: FunctionEntryEvidence::RomHeaderEntrypoint,
                proposed_state: ProofState::Proven,
            });
            facts
                .conclude(
                    function_entry_subject(&entry),
                    ProofState::Proven,
                    vec![mapping, claim],
                    "synthetic_boot_entry",
                )
                .unwrap();
            fn64_discover::DiscoveryOutcome::BootBankOnly { facts }
        };

        let budget = 2_500_000;
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::complete_modeled_tasks(budget)
                .with_input_schedule(BootInputScheduleV1::TitleAdvanceV1),
        )
        .unwrap();
        assert_eq!(receipt.schema, BOOT_CAPTURE_RECEIPT_SCHEMA_V2);
        assert_eq!(receipt.superseded_banks, 0);
        assert!(!receipt.is_generational());
        assert!(receipt.requires_guarded_catalog_admission());
        assert_eq!(
            report_input_schedule(Some(&receipt)),
            Some(BootInputScheduleV1::TitleAdvanceV1)
        );
        assert_eq!(report_input_schedule(None), None);

        // `prepare_rom_recompile` routes the non-neutral receipt through the
        // guarded catalog-bound path (even with `superseded_banks == 0`) and
        // closes to 0 unsupported destinations.
        let prepared = prepare_rom_recompile(&rom, make_boot_outcome(), Some(&receipt)).unwrap();
        assert_eq!(prepared.blocking_unsupported, 0);
        assert_eq!(prepared.whole_pack.schema_version, BLOCK_PACK_SCHEMA_V3);
        assert_eq!(prepared.materialized.len(), 2);

        // Verify the admitted fact uses DeterministicBootCaptureV2 and the
        // live `BackedPrecompiledGenerationCatalogV1` rejects stale/unloaded
        // RDRAM before the bank is loaded, activating only on exact SHA-256 match.
        let mut facts = make_boot_outcome().into_facts();
        let admission = admit_boot_capture_receipt_reconciled(&rom, &mut facts, &receipt).unwrap();
        assert_eq!(admission.admitted_banks.len(), 1);
        assert!(matches!(
            admission.admitted_banks[0].evaluated_receipt.evaluator,
            MaterializationEvaluatorV1::DeterministicBootCaptureV2 {
                input_schedule: BootInputScheduleV1::TitleAdvanceV1,
                ..
            }
        ));
        let captured_banks: Vec<BootCaptureBankV1> = admission
            .admitted_banks
            .into_iter()
            .map(|entry| entry.bank)
            .collect();
        let dense_pack = build_dense_aot_pack_v1(
            &rom,
            &[DenseAotGenerationInput {
                name: BOOT_BANK,
                source_rom_start: 0x1000,
                source_rom_end: 0x2000,
                load_start: BOOT_START,
                text_start: BOOT_START,
                text_end: BOOT_START + 0x1000,
                data_start: BOOT_START + 0x1000,
                data_end: BOOT_START + 0x1000,
                bss_start: BOOT_START + 0x1000,
                bss_end: BOOT_START + 0x1000,
            }],
        )
        .unwrap();
        let topology = build_generation_topology_with_boot_captures_v1(
            &rom,
            &dense_pack,
            BOOT_BANK,
            ROM_RECOMPILE_RESIDENT_TAIL_IDENTITY_DOMAIN_V1,
            &[],
            &captured_banks,
        )
        .unwrap();
        let mut catalog = build_backed_dense_generation_catalog_with_boot_captures_v1(
            &rom,
            &dense_pack,
            &topology,
            &captured_banks,
        )
        .unwrap();

        assert_eq!(catalog.generations().len(), 1);
        assert_eq!(catalog.generations()[0].origin(), CodeOrigin::BootCapture);

        // Stale/zeroed RDRAM before the scripted bank is loaded MUST be rejected.
        let mut storage = vec![0u8; RDRAM_LEN];
        assert_eq!(
            catalog.resolve_active(GuestPc::new(SLOT)),
            Err(GenerationLookupError::NoActiveGeneration {
                pc: GuestPc::new(SLOT),
            })
        );
        {
            let mem = Rdram::new(&mut storage);
            let err = catalog
                .activate_for_fetch(GuestPc::new(SLOT), &mem)
                .expect_err("guarded catalog must reject stale/unloaded RDRAM before bank is loaded");
            assert!(
                matches!(err, GenerationLookupError::AotMiss(ref miss) if miss.va_start == GuestPc::new(SLOT)),
                "expected AotMiss at 0x{SLOT:08x}, got {err:?}"
            );
        }

        // Once live RDRAM holds the exact captured bytes, activation succeeds.
        {
            let mut mem = Rdram::new(&mut storage);
            for (i, &w) in payload_words.iter().enumerate() {
                mem.store_w(u64::from(SLOT) + (i as u64) * 4, w);
            }
            let activated = catalog
                .activate_for_fetch(GuestPc::new(SLOT), &mem)
                .expect("exact live RDRAM bytes must activate guarded BootCapture generation");
            assert_eq!(activated.entry.pc, GuestPc::new(SLOT));
        }

        // Mutating 1 bit in RDRAM + write-watch invalidation rejects re-activation.
        let retired = catalog
            .invalidate_physical_write(0x0020_0000, 0x0020_0004)
            .unwrap();
        assert_eq!(retired.len(), 1);
        assert_eq!(
            catalog.resolve_active(GuestPc::new(SLOT)),
            Err(GenerationLookupError::NoActiveGeneration {
                pc: GuestPc::new(SLOT),
            })
        );
        {
            let mut mem = Rdram::new(&mut storage);
            mem.store_w(u64::from(SLOT), payload_words[0] ^ 1);
            let err = catalog
                .activate_for_fetch(GuestPc::new(SLOT), &mem)
                .expect_err("mutated RDRAM must fail live SHA-256 verification");
            assert!(
                matches!(err, GenerationLookupError::AotMiss(ref miss) if miss.va_start == GuestPc::new(SLOT)),
                "expected AotMiss after mutation, got {err:?}"
            );
        }

        let pc = GuestPc::new(SLOT);
        let mut mem = Rdram::new(&mut storage);
        assert!(matches!(
            catalog.activate_for_fetch(GuestPc::new(0), &mem),
            Err(GenerationLookupError::UnmappedPc { .. })
        ));
        // Loading identical bytes elsewhere cannot validate a stale pointer.
        for (i, &word) in payload_words.iter().enumerate() {
            mem.store_w(u64::from(SLOT + 0x1000) + 4 * i as u64, word);
        }
        assert!(matches!(
            catalog.activate_for_fetch(pc, &mem),
            Err(GenerationLookupError::AotMiss(_))
        ));
        // Reuse requires the exact image, including the non-entry words.
        for replacement in [0, payload_words[1] ^ 1] {
            for (i, &word) in payload_words.iter().enumerate() {
                mem.store_w(u64::from(SLOT) + 4 * i as u64, word);
            }
            assert_eq!(catalog.activate_for_fetch(pc, &mem).unwrap().entry.pc, pc);
            mem.store_w(u64::from(SLOT | 0x2000_0000) + 4, replacement);
            assert_eq!(
                catalog
                    .invalidate_physical_write(0x0020_0004, 0x0020_0008)
                    .unwrap()
                    .len(),
                1
            );
            assert!(catalog.resolve_active(pc).is_err());
            assert!(matches!(
                catalog.activate_for_fetch(pc, &mem),
                Err(GenerationLookupError::AotMiss(_))
            ));
        }

        // A `Realistic250k` receipt takes the same guarded route under a
        // neutral schedule. With both pad waits removed, the boot loads the
        // same bank untouched.
        let mut pad_free = raw.clone();
        for off in (0x1000..0x2000).step_by(4) {
            if pad_free[off..off + 4] == 0x154b_fff8u32.to_be_bytes() {
                put_u32(&mut pad_free, off, 0);
            }
        }
        let pad_free_rom = fn64_discover::normalize(&pad_free).unwrap();
        let legacy = run_deterministic_boot_capture(
            &pad_free_rom,
            BootCaptureConfigV1::complete_modeled_tasks(budget),
        )
        .unwrap();
        assert_eq!(
            legacy.schema,
            fn64_discover::boot_capture::BOOT_CAPTURE_RECEIPT_SCHEMA_V1
        );
        assert!(!legacy.requires_guarded_catalog_admission());
        let realistic = run_deterministic_boot_capture(
            &pad_free_rom,
            BootCaptureConfigV1::complete_modeled_tasks(budget)
                .with_vi_cadence(BootCaptureViCadenceV2::Realistic250k),
        )
        .unwrap();
        assert_eq!(realistic.schema, BOOT_CAPTURE_RECEIPT_SCHEMA_V2);
        assert_eq!(realistic.input_schedule, BootInputScheduleV1::Neutral);
        assert_eq!(realistic.banks, legacy.banks);
        assert!(!realistic.is_generational());
        assert!(realistic.requires_guarded_catalog_admission());
        assert_eq!(report_input_schedule(Some(&realistic)), None);
        assert_eq!(
            report_vi_cadence(Some(&realistic)),
            Some(BootCaptureViCadenceV2::Realistic250k)
        );
        assert_eq!(report_vi_cadence(Some(&receipt)), None);
        assert_eq!(report_vi_cadence(Some(&legacy)), None);
        assert_eq!(report_vi_cadence(None), None);
        let realistic_prepared =
            prepare_rom_recompile(&pad_free_rom, make_boot_outcome(), Some(&realistic)).unwrap();
        assert_eq!(realistic_prepared.blocking_unsupported, 0);
        assert_eq!(realistic_prepared.whole_pack.schema_version, BLOCK_PACK_SCHEMA_V3);
        assert_eq!(realistic_prepared.materialized.len(), 2);
        let mut realistic_facts = make_boot_outcome().into_facts();
        let realistic_admission =
            admit_boot_capture_receipt_reconciled(&pad_free_rom, &mut realistic_facts, &realistic)
                .unwrap();
        assert!(matches!(
            realistic_admission.admitted_banks[0].evaluated_receipt.evaluator,
            MaterializationEvaluatorV1::DeterministicBootCaptureV2 {
                input_schedule: BootInputScheduleV1::Neutral,
                vi_cadence: BootCaptureViCadenceV2::Realistic250k,
                ..
            }
        ));

        // Discriminating routing proof through `prepare_rom_recompile` itself:
        // a non-generational (`superseded_banks == 0`, `generation == 0`) KUSEG
        // TLB alias of resident `boot` physical memory succeeds on V1 Neutral's
        // flat resident path, whereas an otherwise identical V2 `TitleAdvanceV1`
        // receipt MUST enter guarded catalog admission and fail closed with
        // `GenerationalBootPhysicalAlias` (never falling through to flat resident).
        let mut alias_raw = vec![0u8; 0x3000];
        put_u32(&mut alias_raw, 0x00, 0x8037_1240);
        put_u32(&mut alias_raw, 0x08, BOOT_START);
        let alias_boot_words: &[u32] = &[
            0x4080_2800, // mtc0  $zero, PageMask (4 KiB pages)
            0x3c08_0020, // lui   $t0, 0x0020 (EntryHi VPN2 = 0x0020_0000)
            0x4088_5000, // mtc0  $t0, EntryHi
            0x2408_001b, // addiu $t0, $zero, 0x1b (EntryLo0: PFN=0, C=3, D=0, V=1, G=1)
            0x4088_1000, // mtc0  $t0, EntryLo0
            0x2408_0001, // addiu $t0, $zero, 0x01 (EntryLo1: invalid, G=1)
            0x4088_1800, // mtc0  $t0, EntryLo1
            0x4080_0000, // mtc0  $zero, Index (slot 0)
            0x4200_0002, // tlbwi
            0x3c08_0020, // lui   $t0, 0x0020
            0x3508_0440, // ori   $t0, $t0, 0x0440
            0x0100_0008, // jr    $t0
            0x0000_0000, // nop
        ];
        for (i, &w) in alias_boot_words.iter().enumerate() {
            put_u32(&mut alias_raw, 0x1000 + i * 4, w);
        }
        put_u32(&mut alias_raw, 0x1040, 0x2402_0077); // addiu $v0, $zero, 0x77
        put_u32(&mut alias_raw, 0x1044, 0x03e0_0008); // jr    $ra
        put_u32(&mut alias_raw, 0x1048, 0x0000_0000); // nop
        let alias_rom = fn64_discover::normalize(&alias_raw).unwrap();

        let neutral_alias = run_deterministic_boot_capture(
            &alias_rom,
            BootCaptureConfigV1::stop_at_first_launch(2_048),
        )
        .unwrap();
        assert!(!neutral_alias.requires_guarded_catalog_admission());
        let neutral_prepared =
            prepare_rom_recompile(&alias_rom, make_boot_outcome(), Some(&neutral_alias))
                .expect("V1 Neutral non-generational KUSEG boot alias uses flat resident path");
        assert_eq!(neutral_prepared.blocking_unsupported, 0);

        let scripted_alias = run_deterministic_boot_capture(
            &alias_rom,
            BootCaptureConfigV1::complete_modeled_tasks(2_048)
                .with_input_schedule(BootInputScheduleV1::TitleAdvanceV1),
        )
        .unwrap();
        assert_eq!(scripted_alias.schema, BOOT_CAPTURE_RECEIPT_SCHEMA_V2);
        assert_eq!(scripted_alias.superseded_banks, 0);
        assert!(!scripted_alias.is_generational());
        assert!(scripted_alias.requires_guarded_catalog_admission());
        let alias_err = match prepare_rom_recompile(
            &alias_rom,
            make_boot_outcome(),
            Some(&scripted_alias),
        ) {
            Ok(_) => panic!(
                "V2 non-generational receipt must route through guarded catalog admission and reject resident boot physical alias"
            ),
            Err(err) => err,
        };
        assert!(
            alias_err.contains("aliases resident \"boot\" physical span"),
            "unexpected V2 guarded-routing rejection: {alias_err}"
        );
    }

    #[test]
    fn w7_in_boot_shadow_capture_routes_through_guarded_catalog_and_trims_stale_tail() {
        use fn64_discover::boot_capture::{run_deterministic_boot_capture, BootCaptureConfigV1};
        use fn64_discover::facts::{
            function_entry_subject, BankAddr, CandidateDetector, Fact, FactDb, ProofState,
            RomAddressSpace,
        };

        const BOOT_START: u32 = 0x8000_0400;
        const BOOT_LEN: u32 = 0x2000;
        const OVERLAY_VA: u32 = 0x8000_1400;
        const OVERLAY_PA: u32 = 0x0000_1400;
        const OVERLAY_ROM: u32 = 0x4000;

        let put_u32 = |buf: &mut [u8], off: usize, word: u32| {
            buf[off..off + 4].copy_from_slice(&word.to_be_bytes());
        };
        let mut raw = vec![0u8; 0x5000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, BOOT_START);
        let boot_words: [u32; 16] = [
            0x03e0_8025, // or $s0, $ra, $zero
            0x3c08_a460, // lui $t0, 0xa460 (PI regs)
            0x3409_1400, // ori $t1, $zero, 0x1400 (PA 0x0000_1400)
            0xad09_0000, // sw  $t1, 0x00($t0) (PI_DRAM_ADDR)
            0x3c09_1000, // lui $t1, 0x1000
            0x3529_4000, // ori $t1, $t1, 0x4000 (ROM 0x4000)
            0xad09_0004, // sw  $t1, 0x04($t0) (PI_CART_ADDR)
            0x2409_000f, // addiu $t1, $zero, 15 (16 bytes)
            0xad09_000c, // sw  $t1, 0x0c($t0) (PI_WR_LEN)
            0x0c00_0500, // jal 0x8000_1400 (calls in-boot-shadow overlay!)
            0x0000_0000, // nop
            0x0200_f825, // or $ra, $s0, $zero
            0x03e0_0008, // jr $ra
            0x0000_0000, // nop
            0x0000_0000,
            0x0000_0000,
        ];
        for (i, &w) in boot_words.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + i * 4, w);
        }
        // Raw boot tail at 0x8000_1400 (ROM 0x2000) holds stale data (`jal 0x805b_ec78`):
        put_u32(&mut raw, 0x2000, 0x0c16_fb1e);
        put_u32(&mut raw, 0x2004, 0x0000_0000);
        put_u32(&mut raw, 0x2008, 0x03e0_0008);
        put_u32(&mut raw, 0x200c, 0x0000_0000);
        // Real overlay at ROM 0x4000:
        put_u32(&mut raw, OVERLAY_ROM as usize, 0x2402_002a); // addiu $v0, $zero, 42
        put_u32(&mut raw, OVERLAY_ROM as usize + 4, 0x03e0_0008); // jr $ra
        put_u32(&mut raw, OVERLAY_ROM as usize + 8, 0x0000_0000); // nop
        put_u32(&mut raw, OVERLAY_ROM as usize + 12, 0x0000_0000);

        let rom = fn64_discover::rom::normalize(&raw).unwrap();
        let make_outcome = || {
            let mut facts = FactDb::new();
            let mapping = facts.insert(Fact::RomMapping {
                bank: BOOT_BANK.to_owned(),
                rom_space: RomAddressSpace::Physical,
                rom_start: 0x1000,
                rom_end: 0x1000 + BOOT_LEN,
                va_start: BOOT_START,
                va_end: BOOT_START + BOOT_LEN,
            });
            facts
                .conclude(
                    format!("bank:{BOOT_BANK}"),
                    ProofState::Proven,
                    vec![mapping],
                    "test_boot",
                )
                .unwrap();
            let entry = BankAddr::new(BOOT_BANK, BOOT_START);
            let entry_fact = facts.insert(Fact::FunctionEntryClaim {
                target: entry.clone(),
                detector: CandidateDetector::HardwareEntrypoint,
                evidence: FunctionEntryEvidence::RomHeaderEntrypoint,
                proposed_state: ProofState::Proven,
            });
            facts
                .conclude(
                    function_entry_subject(&entry),
                    ProofState::Proven,
                    vec![mapping, entry_fact],
                    "test_boot_entry",
                )
                .unwrap();
            fn64_discover::DiscoveryOutcome::BootBankOnly { facts }
        };

        // Cold without capture decodes stale `jal 0x805b_ec78` -> 1 blocking unsupported.
        let cold = prepare_rom_recompile(&rom, make_outcome(), None).unwrap();
        assert_eq!(cold.blocking_unsupported, 1);

        // Capture captures [0x8000_1400, 0x8000_1410) at gen 0, trims `boot` to
        // [0x8000_0400, 0x8000_1400), routes through GenerationTopologyV1 +
        // BackedPrecompiledGenerationCatalogV1, and drives unsupported to 0.
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(4_096),
        )
        .unwrap();
        assert_eq!(receipt.banks.len(), 1);
        assert_eq!(receipt.banks[0].physical_start, OVERLAY_PA);
        assert_eq!(receipt.banks[0].va_start, OVERLAY_VA);

        let prepared = prepare_rom_recompile(&rom, make_outcome(), Some(&receipt)).unwrap();
        assert_eq!(prepared.blocking_unsupported, 0);
        let boot_bank = prepared
            .physical
            .iter()
            .find(|b| b.bank == BOOT_BANK)
            .unwrap();
        assert_eq!(boot_bank.va_end, OVERLAY_VA);
        assert_eq!(prepared.whole_pack.schema_version, BLOCK_PACK_SCHEMA_V3);
        assert_eq!(prepared.materialized.len(), 2);
    }

    #[test]
    fn w7_static_recovered_overlay_supersedes_stale_boot_tail_and_preserves_clean_resident_tail() {
        use fn64_discover::facts::{
            function_entry_subject, BankAddr, CandidateDetector, Fact, FactDb, ProofState,
            RomAddressSpace,
        };
        use fn64_discover::overlay_regions::{
            CandidateRecord, CandidateTable, DestinationFieldSemantics, OverlayRecovery,
            SourceEndSemantics, TableAdmission,
        };

        const BOOT_START: u32 = 0x8000_0400;
        const BOOT_LEN: u32 = 0x2000;
        const OV_VA: u32 = 0x8000_1400;
        const OV_ROM: u32 = 0x4000;
        const OV_LEN: u32 = 0x400;

        let put_u32 = |buf: &mut [u8], off: usize, word: u32| {
            buf[off..off + 4].copy_from_slice(&word.to_be_bytes());
        };
        let build = |stale_tail: bool| {
            let mut raw = vec![0u8; 0x5000];
            put_u32(&mut raw, 0x00, 0x8037_1240);
            put_u32(&mut raw, 0x08, BOOT_START);
            // Boot calls 0x8000_1400 then returns.
            put_u32(&mut raw, 0x1000, 0x0c00_0500); // jal 0x8000_1400
            put_u32(&mut raw, 0x1004, 0x0000_0000); // nop
            put_u32(&mut raw, 0x1008, 0x03e0_0008); // jr $ra
            put_u32(&mut raw, 0x100c, 0x0000_0000); // nop
            if stale_tail {
                // Raw IPL3 tail holds stale data (`jal 0x805b_ec78`).
                put_u32(&mut raw, 0x2000, 0x0c16_fb1e);
                put_u32(&mut raw, 0x2004, 0x0000_0000);
            } else {
                // Raw IPL3 tail holds real resident `boot` code (`addiu $v0, 1; jr $ra; nop`).
                put_u32(&mut raw, 0x2000, 0x2402_0001);
                put_u32(&mut raw, 0x2004, 0x03e0_0008);
                put_u32(&mut raw, 0x2008, 0x0000_0000);
            }
            // Real recovered_overlay_0 at ROM 0x4000 -> VA 0x8000_1400:
            put_u32(&mut raw, OV_ROM as usize, 0x2402_0009); // addiu $v0, $zero, 9
            put_u32(&mut raw, OV_ROM as usize + 4, 0x03e0_0008); // jr $ra
            put_u32(&mut raw, OV_ROM as usize + 8, 0x0000_0000); // nop

            // Descriptor table at ROM 0x3800 (12-byte load-only record: rom_start, rom_end, vram_dest).
            put_u32(&mut raw, 0x3800, OV_ROM);
            put_u32(&mut raw, 0x3804, OV_ROM + OV_LEN);
            put_u32(&mut raw, 0x3808, OV_VA);

            let rom = fn64_discover::rom::normalize(&raw).unwrap();
            let mut facts = FactDb::new();
            let boot_map = facts.insert(Fact::RomMapping {
                bank: BOOT_BANK.to_owned(),
                rom_space: RomAddressSpace::Physical,
                rom_start: 0x1000,
                rom_end: 0x1000 + BOOT_LEN,
                va_start: BOOT_START,
                va_end: BOOT_START + BOOT_LEN,
            });
            facts
                .conclude(
                    format!("bank:{BOOT_BANK}"),
                    ProofState::Proven,
                    vec![boot_map],
                    "test_boot",
                )
                .unwrap();
            let entry = BankAddr::new(BOOT_BANK, BOOT_START);
            let entry_fact = facts.insert(Fact::FunctionEntryClaim {
                target: entry.clone(),
                detector: CandidateDetector::HardwareEntrypoint,
                evidence: FunctionEntryEvidence::RomHeaderEntrypoint,
                proposed_state: ProofState::Proven,
            });
            facts
                .conclude(
                    function_entry_subject(&entry),
                    ProofState::Proven,
                    vec![boot_map, entry_fact],
                    "test_boot_entry",
                )
                .unwrap();
            let ov_map = facts.insert(Fact::RomMapping {
                bank: "recovered_overlay_0".to_owned(),
                rom_space: RomAddressSpace::Physical,
                rom_start: OV_ROM,
                rom_end: OV_ROM + OV_LEN,
                va_start: OV_VA,
                va_end: OV_VA + OV_LEN,
            });
            facts
                .conclude(
                    "bank:recovered_overlay_0".to_owned(),
                    ProofState::Proven,
                    vec![ov_map],
                    "test_overlay",
                )
                .unwrap();

            let table = CandidateTable {
                table_rom_offset: 0x3800,
                record_stride: 12,
                field_rom_start: 0,
                field_rom_end: 4,
                field_vram_dest: 8,
                source_end_field: SourceEndSemantics::ExclusiveEnd,
                destination_field: DestinationFieldSemantics::Start,
                records: vec![CandidateRecord {
                    rom_start: OV_ROM,
                    rom_end: OV_ROM + OV_LEN,
                    vram_dest: OV_VA,
                }],
            };
            let recovery = OverlayRecovery {
                config: SearchConfig::aki_family(),
                delta_config: DeltaVoteConfig::default(),
                min_mapped_regions: 1,
                candidate_tables: vec![table.clone()],
                admissions: vec![TableAdmission {
                    table,
                    mapped_regions: 1,
                    admitted: true,
                    region_deltas: vec![Some((OV_VA.wrapping_sub(OV_ROM), OV_VA))],
                }],
            };
            let outcome = fn64_discover::DiscoveryOutcome::RecoveredOverlays {
                facts,
                recovery: Box::new(recovery),
                supplementary_pi_dma: None,
            };
            (rom, outcome)
        };

        // Positive: stale boot tail trimmed to OV_VA -> overlay resolves `jal 0x8000_1400`, u=0.
        let (rom_stale, outcome_stale) = build(true);
        let prepared_stale = prepare_rom_recompile(&rom_stale, outcome_stale, None).unwrap();
        assert_eq!(prepared_stale.blocking_unsupported, 0);
        let boot_stale = prepared_stale
            .physical
            .iter()
            .find(|b| b.bank == BOOT_BANK)
            .unwrap();
        assert_eq!(boot_stale.va_end, OV_VA);

        // Negative: clean resident boot tail MUST NOT be trimmed (preserves ResidentTail).
        let (rom_clean, outcome_clean) = build(false);
        let prepared_clean = prepare_rom_recompile(&rom_clean, outcome_clean, None).unwrap();
        assert_eq!(prepared_clean.blocking_unsupported, 0);
        let boot_clean = prepared_clean
            .physical
            .iter()
            .find(|b| b.bank == BOOT_BANK)
            .unwrap();
        assert_eq!(boot_clean.va_end, BOOT_START + BOOT_LEN);
    }

    #[test]
    fn w7_static_tail_trim_respects_capture_executed_boot_words() {
        use fn64_discover::boot_capture::{run_deterministic_boot_capture, BootCaptureConfigV1};
        use fn64_discover::facts::{
            function_entry_subject, BankAddr, CandidateDetector, Fact, FactDb, ProofState,
            RomAddressSpace,
        };
        use fn64_discover::overlay_regions::{
            CandidateRecord, CandidateTable, DestinationFieldSemantics, OverlayRecovery,
            SourceEndSemantics, TableAdmission,
        };

        const BOOT_START: u32 = 0x8000_0400;
        const BOOT_LEN: u32 = 0x2000;
        const OV_VA: u32 = 0x8000_1400;
        const OV_ROM: u32 = 0x4000;
        const OV_LEN: u32 = 0x800; // [0x8000_1400, 0x8000_1c00) covers TAIL_EXEC_VA!
        const TAIL_EXEC_VA: u32 = 0x8000_1800; // >= OV_VA, executed as DirectBootBank!
        const PAYLOAD_VA: u32 = 0x8020_0000;

        let put_u32 = |buf: &mut [u8], off: usize, word: u32| {
            buf[off..off + 4].copy_from_slice(&word.to_be_bytes());
        };
        let mut raw = vec![0u8; 0x5000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, BOOT_START);
        // Boot clears $t2, calls TAIL_EXEC_VA (0x8000_1800, inside [OV_VA, OV_VA + OV_LEN))
        // as original DirectBootBank code, then writes and calls PAYLOAD_VA (0x8020_0000).
        let boot_words = [
            0x03e0_8025u32, // or   $s0, $ra, $zero
            0x0000_5021,    // addu $t2, $zero, $zero
            0x0c00_0600,    // jal  0x8000_1800 (executes original boot word at PA 0x1800!)
            0x0000_0000,    // nop
            0x3c08_8020,    // lui  $t0, 0x8020
            0x3c09_03e0,    // lui  $t1, 0x03e0
            0x3529_0008,    // ori  $t1, $t1, 0x0008 (`jr $ra`)
            0xad09_0000,    // sw   $t1, 0($t0)
            0xad00_0004,    // sw   $zero, 4($t0) (`nop`)
            0x0c08_0000,    // jal  0x8020_0000
            0x0000_0000,    // nop
            0x0200_f825,    // or   $ra, $s0, $zero
            0x03e0_0008,    // jr   $ra
            0x0000_0000,    // nop
        ];
        for (idx, &w) in boot_words.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + idx * 4, w);
        }
        // Original boot helper at 0x8000_1800 (ROM 0x2400): dynamically returns cleanly
        // (since $t2 == 0), while statically reaching an unmapped Expansion Pak call
        // (`jal 0x805b_ec78`), so raw tail fails `validate_static_boot_tail_trim`'s
        // clean-code check and WOULD trim without `capture_boot_executed_max_pa`!
        put_u32(&mut raw, 0x2400, 0x1540_0003); // bne $t2, $zero, 0x8000_1810
        put_u32(&mut raw, 0x2404, 0x0000_0000); // nop
        put_u32(&mut raw, 0x2408, 0x03e0_0008); // jr  $ra
        put_u32(&mut raw, 0x240c, 0x0000_0000); // nop
        put_u32(&mut raw, 0x2410, 0x0c16_fb1e); // jal 0x805b_ec78 (unmapped target)
        put_u32(&mut raw, 0x2414, 0x0000_0000); // nop
        put_u32(&mut raw, 0x2418, 0x03e0_0008); // jr  $ra
        put_u32(&mut raw, 0x241c, 0x0000_0000); // nop

        // Overlay at ROM 0x4000 -> VA [0x8000_1400, 0x8000_1c00): clean code at
        // both OV_VA (0x8000_1400) and TAIL_EXEC_VA (0x8000_1800, offset 0x400).
        put_u32(&mut raw, OV_ROM as usize, 0x2402_0009);
        put_u32(&mut raw, OV_ROM as usize + 4, 0x03e0_0008);
        put_u32(&mut raw, OV_ROM as usize + 8, 0x0000_0000);
        put_u32(&mut raw, OV_ROM as usize + 0x400, 0x2402_0009);
        put_u32(&mut raw, OV_ROM as usize + 0x404, 0x03e0_0008);
        put_u32(&mut raw, OV_ROM as usize + 0x408, 0x0000_0000);
        // Descriptor table at ROM 0x3800:
        put_u32(&mut raw, 0x3800, OV_ROM);
        put_u32(&mut raw, 0x3804, OV_ROM + OV_LEN);
        put_u32(&mut raw, 0x3808, OV_VA);

        let rom = fn64_discover::rom::normalize(&raw).unwrap();
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(4_096),
        )
        .unwrap();
        assert_eq!(receipt.banks.len(), 1);
        assert_eq!(receipt.banks[0].va_start, PAYLOAD_VA);

        let make_base_facts = || {
            let mut facts = FactDb::new();
            let boot_map = facts.insert(Fact::RomMapping {
                bank: BOOT_BANK.to_owned(),
                rom_space: RomAddressSpace::Physical,
                rom_start: 0x1000,
                rom_end: 0x1000 + BOOT_LEN,
                va_start: BOOT_START,
                va_end: BOOT_START + BOOT_LEN,
            });
            facts
                .conclude(
                    format!("bank:{BOOT_BANK}"),
                    ProofState::Proven,
                    vec![boot_map],
                    "test_boot",
                )
                .unwrap();
            let entry = BankAddr::new(BOOT_BANK, BOOT_START);
            let entry_fact = facts.insert(Fact::FunctionEntryClaim {
                target: entry.clone(),
                detector: CandidateDetector::HardwareEntrypoint,
                evidence: FunctionEntryEvidence::RomHeaderEntrypoint,
                proposed_state: ProofState::Proven,
            });
            facts
                .conclude(
                    function_entry_subject(&entry),
                    ProofState::Proven,
                    vec![boot_map, entry_fact],
                    "test_boot_entry",
                )
                .unwrap();
            facts
        };

        let make_recovered_overlays_outcome = || {
            let mut ov_facts = make_base_facts();
            let ov_map = ov_facts.insert(Fact::RomMapping {
                bank: "recovered_overlay_0".to_owned(),
                rom_space: RomAddressSpace::Physical,
                rom_start: OV_ROM,
                rom_end: OV_ROM + OV_LEN,
                va_start: OV_VA,
                va_end: OV_VA + OV_LEN,
            });
            ov_facts
                .conclude(
                    "bank:recovered_overlay_0".to_owned(),
                    ProofState::Proven,
                    vec![ov_map],
                    "test_overlay",
                )
                .unwrap();
            let table = CandidateTable {
                table_rom_offset: 0x3800,
                record_stride: 12,
                field_rom_start: 0,
                field_rom_end: 4,
                field_vram_dest: 8,
                source_end_field: SourceEndSemantics::ExclusiveEnd,
                destination_field: DestinationFieldSemantics::Start,
                records: vec![CandidateRecord {
                    rom_start: OV_ROM,
                    rom_end: OV_ROM + OV_LEN,
                    vram_dest: OV_VA,
                }],
            };
            let recovery = OverlayRecovery {
                config: SearchConfig::aki_family(),
                delta_config: DeltaVoteConfig::default(),
                min_mapped_regions: 1,
                candidate_tables: vec![table.clone()],
                admissions: vec![TableAdmission {
                    table,
                    mapped_regions: 1,
                    admitted: true,
                    region_deltas: vec![Some((OV_VA.wrapping_sub(OV_ROM), OV_VA))],
                }],
            };
            fn64_discover::DiscoveryOutcome::RecoveredOverlays {
                facts: ov_facts,
                recovery: Box::new(recovery),
                supplementary_pi_dma: None,
            }
        };

        // 1a. Baseline WITHOUT capture receipt: overlay covers TAIL_EXEC_VA cleanly
        //     and raw tail fails clean-code check, so static tail trim trims boot to OV_VA.
        let prepared_cold =
            prepare_rom_recompile(&rom, make_recovered_overlays_outcome(), None).unwrap();
        let boot_cold = prepared_cold
            .physical
            .iter()
            .find(|b| b.bank == BOOT_BANK)
            .unwrap();
        assert_eq!(
            boot_cold.va_end, OV_VA,
            "without capture evidence, stale tail covered by clean overlay must trim to OV_VA"
        );

        // 1b. RecoveredOverlays WITH capture receipt: static tail trim at OV_VA
        //     (0x8000_1400) MUST be blocked solely by capture_boot_executed_max_pa
        //     (PA 0x180c >= 0x1400), keeping boot untrimmed so TAIL_EXEC_VA stays intact.
        let prepared = prepare_rom_recompile(
            &rom,
            make_recovered_overlays_outcome(),
            Some(&receipt),
        )
        .unwrap();
        let boot_bank = prepared
            .physical
            .iter()
            .find(|b| b.bank == BOOT_BANK)
            .unwrap();
        assert_eq!(
            boot_bank.va_end,
            BOOT_START + BOOT_LEN,
            "RecoveredOverlays must not trim boot below capture-executed word 0x{TAIL_EXEC_VA:08x}"
        );

        // 2. BootPiDma tail_overlays requesting trim at OV_VA (0x8000_1400) while
        //    capture executed PA 0x180c MUST fail closed with ExecutedBootWordInTail.
        let mut pidma_facts = make_base_facts();
        let pidma_map = pidma_facts.insert(Fact::RomMapping {
            bank: "boot_pidma_0".to_owned(),
            rom_space: RomAddressSpace::Physical,
            rom_start: OV_ROM,
            rom_end: OV_ROM + OV_LEN,
            va_start: OV_VA,
            va_end: OV_VA + OV_LEN,
        });
        pidma_facts
            .conclude(
                "bank:boot_pidma_0".to_owned(),
                ProofState::Proven,
                vec![pidma_map],
                "test_pidma",
            )
            .unwrap();
        let sha = format!(
            "{:x}",
            sha2::Sha256::digest(&rom.bytes[OV_ROM as usize..(OV_ROM + OV_LEN) as usize])
        );
        let recipe = OverlayLoadRecipeV1 {
            schema: OVERLAY_RECIPE_SCHEMA_V1.to_owned(),
            descriptor_rom_offset: 0,
            rom_start: OV_ROM,
            rom_end: OV_ROM + OV_LEN,
            load_start: OV_VA,
            text_start: OV_VA,
            text_end: OV_VA + OV_LEN,
            data_start: OV_VA + OV_LEN,
            data_end: OV_VA + OV_LEN,
            bss_start: OV_VA + OV_LEN,
            bss_end: OV_VA + OV_LEN,
            loaded_sha256: sha.clone(),
            text_sha256: sha,
        };
        let err = prepare_rom_recompile(
            &rom,
            fn64_discover::DiscoveryOutcome::BootPiDma {
                facts: pidma_facts,
                tail_overlays: Some(fn64_discover::banks::BootPiDmaTailOverlays {
                    boot_trim_va_end: OV_VA,
                    recipes: vec![("boot_pidma_0".to_owned(), recipe)],
                }),
            },
            Some(&receipt),
        )
        .err()
        .expect("BootPiDma tail trim below capture-executed boot word must fail closed");
        assert!(
            err.contains("ExecutedBootWordInTail"),
            "expected ExecutedBootWordInTail refusal, got: {err}"
        );
    }

    #[test]
    fn batch6a_swappable_overlay_overlap_and_unbounded_load_only_promote_to_guarded_catalog() {
        use fn64_cpu_runtime::{
            CodeOrigin, GenerationLookupError, GuestPc, Rdram, RDRAM_LEN,
        };
        use fn64_discover::boot_capture::{
            admit_boot_capture_receipt_reconciled, run_deterministic_boot_capture,
            BootCaptureConfigV1, BOOT_CAPTURE_RECEIPT_SCHEMA_V1,
        };
        use fn64_discover::facts::{
            function_entry_subject, BankAddr, CandidateDetector, Fact, FactDb,
            FunctionEntryEvidence, MappingAddressSpace, ProofState, RomAddressSpace,
        };
        use fn64_discover::delta_vote::DeltaVoteConfig;
        use fn64_discover::overlay_regions::{
            CandidateRecord, CandidateTable, DestinationFieldSemantics,
            OverlayRecovery, SearchConfig, SourceEndSemantics, TableAdmission,
        };

        const BOOT_START: u32 = 0x8000_0400;
        const BOOT_LEN: u32 = 0x1000;
        const SLOT_VA: u32 = 0x8020_0000;
        const CAPTURED_ROM: u32 = 0x2000;
        const OVERLAY_ROM: u32 = 0x3000;
        const OVERLAY_LEN: u32 = 0x40;
        const UNCOMPOSED_ROM: u32 = 0x4000;
        const UNCOMPOSED_LEN: u32 = 0x40;

        let put_u32 = |buf: &mut [u8], off: usize, word: u32| {
            buf[off..off + 4].copy_from_slice(&word.to_be_bytes());
        };
        let jal = |target: u32| -> u32 { (3 << 26) | ((target >> 2) & 0x03ff_ffff) };

        let mut raw = vec![0u8; 0x6000];
        put_u32(&mut raw, 0x00, 0x8037_1240);
        put_u32(&mut raw, 0x08, BOOT_START);
        // Boot PI-DMAs 0x40 bytes from ROM 0x2000 to SLOT_VA (0x8020_0000) and calls it.
        let boot_words: [u32; 16] = [
            0x27bd_fff0,
            0xafbf_000c,
            0x3c08_a460, // lui   $t0, 0xa460 (PI_BASE)
            0x3c09_0020, // lui   $t1, 0x0020 (PA 0x0020_0000)
            0xad09_0000, // sw    $t1, 0($t0) (PI_DRAM_ADDR)
            0x3c09_1000, // lui   $t1, 0x1000
            0x3529_2000, // ori   $t1, $t1, 0x2000 (ROM 0x2000)
            0xad09_0004, // sw    $t1, 4($t0) (PI_CART_ADDR)
            0x2409_003f, // addiu $t1, $zero, 63 (64 bytes)
            0xad09_000c, // sw    $t1, 12($t0) (PI_WR_LEN)
            jal(SLOT_VA),
            0x0000_0000,
            0x8fbf_000c,
            0x27bd_0010,
            0x03e0_0008,
            0x0000_0000,
        ];
        for (i, &w) in boot_words.iter().enumerate() {
            put_u32(&mut raw, 0x1000 + i * 4, w);
        }
        // Captured image at ROM 0x2000 -> VA 0x8020_0000 (returns 0x2a).
        let captured_words: [u32; 4] = [0x2402_002a, 0x03e0_0008, 0x0000_0000, 0x0000_0000];
        for (i, &w) in captured_words.iter().enumerate() {
            put_u32(&mut raw, CAPTURED_ROM as usize + i * 4, w);
        }
        // Competing statically-recovered swappable overlay at ROM 0x3000 -> VA 0x8020_0000 (returns 0x99).
        put_u32(&mut raw, OVERLAY_ROM as usize, 0x2402_0099);
        put_u32(&mut raw, OVERLAY_ROM as usize + 4, 0x03e0_0008);
        put_u32(&mut raw, OVERLAY_ROM as usize + 8, 0x0000_0000);
        // Uncomposed second overlay at ROM 0x4000 -> VA 0x8025_0000.
        put_u32(&mut raw, UNCOMPOSED_ROM as usize, 0x2402_0055);
        put_u32(&mut raw, UNCOMPOSED_ROM as usize + 4, 0x03e0_0008);
        put_u32(&mut raw, UNCOMPOSED_ROM as usize + 8, 0x0000_0000);

        // Load-only 3-word descriptor table at ROM 0x1800 (for SLOT_VA = 0x8020_0000).
        put_u32(&mut raw, 0x1800, OVERLAY_ROM);
        put_u32(&mut raw, 0x1804, OVERLAY_ROM + OVERLAY_LEN);
        put_u32(&mut raw, 0x1808, SLOT_VA);
        // Load-only 3-word descriptor table at ROM 0x1840 (for disjoint 0x8028_0000 + uncomposed).
        put_u32(&mut raw, 0x1840, OVERLAY_ROM);
        put_u32(&mut raw, 0x1844, OVERLAY_ROM + OVERLAY_LEN);
        put_u32(&mut raw, 0x1848, 0x8028_0000);
        put_u32(&mut raw, 0x1850, UNCOMPOSED_ROM);
        put_u32(&mut raw, 0x1854, UNCOMPOSED_ROM + UNCOMPOSED_LEN);
        put_u32(&mut raw, 0x1858, 0x8025_0000);

        let rom = fn64_discover::rom::normalize(&raw).unwrap();
        let receipt = run_deterministic_boot_capture(
            &rom,
            BootCaptureConfigV1::stop_at_first_launch(10_000),
        )
        .unwrap();
        assert_eq!(receipt.schema, BOOT_CAPTURE_RECEIPT_SCHEMA_V1);
        assert_eq!(receipt.superseded_banks, 0);
        assert!(!receipt.requires_guarded_catalog_admission());
        assert_eq!(receipt.banks.len(), 1);
        assert_eq!(receipt.banks[0].va_start, SLOT_VA);

        let make_overlay_outcome =
            |table_rom_offset: u32, overlay_va: u32, contradicted_uncomposed: bool| {
            let mut facts = FactDb::new();
            let boot_map = facts.insert(Fact::RomMapping {
                bank: BOOT_BANK.to_owned(),
                rom_space: RomAddressSpace::Physical,
                rom_start: 0x1000,
                rom_end: 0x1000 + BOOT_LEN,
                va_start: BOOT_START,
                va_end: BOOT_START + BOOT_LEN,
            });
            facts
                .conclude(
                    format!("bank:{BOOT_BANK}"),
                    ProofState::Proven,
                    vec![boot_map],
                    "test_boot",
                )
                .unwrap();
            let entry = BankAddr::new(BOOT_BANK, BOOT_START);
            let entry_fact = facts.insert(Fact::FunctionEntryClaim {
                target: entry.clone(),
                detector: CandidateDetector::HardwareEntrypoint,
                evidence: FunctionEntryEvidence::RomHeaderEntrypoint,
                proposed_state: ProofState::Proven,
            });
            facts
                .conclude(
                    function_entry_subject(&entry),
                    ProofState::Proven,
                    vec![boot_map, entry_fact],
                    "test_boot_entry",
                )
                .unwrap();

            let ov_map = facts.insert(Fact::RomMapping {
                bank: "recovered_overlay_0".to_owned(),
                rom_space: RomAddressSpace::Physical,
                rom_start: OVERLAY_ROM,
                rom_end: OVERLAY_ROM + OVERLAY_LEN,
                va_start: overlay_va,
                va_end: overlay_va + OVERLAY_LEN,
            });
            let ov_load = facts.insert(Fact::LoadImageTableRecord {
                table: "test_overlays".to_owned(),
                bank: Some("recovered_overlay_0".to_owned()),
                table_space: RomAddressSpace::Physical,
                table_offset: table_rom_offset,
                index: 0,
                source_space: MappingAddressSpace::PhysicalRom,
                source_start: OVERLAY_ROM,
                source_end: OVERLAY_ROM + OVERLAY_LEN,
                destination_space: MappingAddressSpace::Vram,
                destination_start: overlay_va,
                destination_end: overlay_va + OVERLAY_LEN,
            });
            facts
                .conclude(
                    "bank:recovered_overlay_0".to_owned(),
                    ProofState::Proven,
                    vec![ov_map, ov_load],
                    "test_overlay",
                )
                .unwrap();

            let mut records = vec![CandidateRecord {
                rom_start: OVERLAY_ROM,
                rom_end: OVERLAY_ROM + OVERLAY_LEN,
                vram_dest: overlay_va,
            }];
            let mut region_deltas = vec![Some((overlay_va.wrapping_sub(OVERLAY_ROM), overlay_va))];
            if contradicted_uncomposed {
                // Contradict delta_vote on the second record so
                // `admitted_load_only_arenas` returns `AdmittedOverlayArenas::Unbounded`.
                records.push(CandidateRecord {
                    rom_start: UNCOMPOSED_ROM,
                    rom_end: UNCOMPOSED_ROM + UNCOMPOSED_LEN,
                    vram_dest: 0x8025_0000,
                });
                region_deltas.push(Some((
                    0x8030_0000u32.wrapping_sub(UNCOMPOSED_ROM),
                    0x8030_0000,
                )));
            }
            let table = CandidateTable {
                table_rom_offset,
                record_stride: 0x10,
                field_rom_start: 0,
                field_rom_end: 4,
                field_vram_dest: 8,
                source_end_field: SourceEndSemantics::ExclusiveEnd,
                destination_field: DestinationFieldSemantics::Start,
                records,
            };
            let recovery = OverlayRecovery {
                config: SearchConfig::aki_family(),
                delta_config: DeltaVoteConfig::default(),
                min_mapped_regions: 1,
                candidate_tables: vec![table.clone()],
                admissions: vec![TableAdmission {
                    table,
                    mapped_regions: 1,
                    admitted: true,
                    region_deltas,
                }],
            };
            fn64_discover::DiscoveryOutcome::RecoveredOverlays {
                facts,
                recovery: Box::new(recovery),
                supplementary_pi_dma: None,
            }
        };

        // 1. Non-generational V1 receipt overlapping swappable `recovered_overlay_0`
        //    at SLOT_VA (0x8020_0000) with competing code bytes:
        //    - `admit_boot_capture_receipt_reconciled` sets `requires_guarded_catalog == true`.
        //    - `prepare_rom_recompile` composes through `GenerationTopologyV1` +
        //      `BackedPrecompiledGenerationCatalogV1` and closes to `u == 0`.
        let mut adm_facts = make_overlay_outcome(0x1800, SLOT_VA, false).into_facts();
        let admission =
            admit_boot_capture_receipt_reconciled(&rom, &mut adm_facts, &receipt).unwrap();
        assert!(admission.requires_guarded_catalog);
        assert_eq!(admission.admitted_banks.len(), 1);
        let prepared = prepare_rom_recompile(
            &rom,
            make_overlay_outcome(0x1800, SLOT_VA, false),
            Some(&receipt),
        )
        .expect("swappable-overlay overlap must compose through guarded catalog");
        assert_eq!(prepared.blocking_unsupported, 0);
        assert_eq!(prepared.whole_pack.schema_version, BLOCK_PACK_SCHEMA_V3);
        assert!(prepared
            .materialized
            .iter()
            .any(|b| b.bank == "boot_capture_80200000"));

        // Verify live `BackedPrecompiledGenerationCatalogV1` guards both generations
        // (Overlay + BootCapture) with SHA-256 activation checks.
        let captured_banks: Vec<BootCaptureBankV1> = admission
            .admitted_banks
            .into_iter()
            .map(|entry| entry.bank)
            .collect();
        let ov_sha = format!(
            "{:x}",
            sha2::Sha256::digest(&rom.bytes[OVERLAY_ROM as usize..(OVERLAY_ROM + OVERLAY_LEN) as usize])
        );
        let ov_recipe = OverlayLoadRecipeV1 {
            schema: OVERLAY_RECIPE_SCHEMA_V1.to_owned(),
            descriptor_rom_offset: 0x1800,
            rom_start: OVERLAY_ROM,
            rom_end: OVERLAY_ROM + OVERLAY_LEN,
            load_start: SLOT_VA,
            text_start: SLOT_VA,
            text_end: SLOT_VA + OVERLAY_LEN,
            data_start: SLOT_VA + OVERLAY_LEN,
            data_end: SLOT_VA + OVERLAY_LEN,
            bss_start: SLOT_VA + OVERLAY_LEN,
            bss_end: SLOT_VA + OVERLAY_LEN,
            loaded_sha256: ov_sha.clone(),
            text_sha256: ov_sha,
        };
        let dense_pack = build_dense_aot_pack_v1(
            &rom,
            &[
                DenseAotGenerationInput {
                    name: BOOT_BANK,
                    source_rom_start: 0x1000,
                    source_rom_end: 0x1000 + BOOT_LEN,
                    load_start: BOOT_START,
                    text_start: BOOT_START,
                    text_end: BOOT_START + BOOT_LEN,
                    data_start: BOOT_START + BOOT_LEN,
                    data_end: BOOT_START + BOOT_LEN,
                    bss_start: BOOT_START + BOOT_LEN,
                    bss_end: BOOT_START + BOOT_LEN,
                },
                DenseAotGenerationInput::from(("recovered_overlay_0", &ov_recipe)),
            ],
        )
        .unwrap();
        let topology = build_generation_topology_with_boot_captures_v1(
            &rom,
            &dense_pack,
            BOOT_BANK,
            ROM_RECOMPILE_RESIDENT_TAIL_IDENTITY_DOMAIN_V1,
            &[ov_recipe],
            &captured_banks,
        )
        .unwrap();
        let mut catalog = build_backed_dense_generation_catalog_with_boot_captures_v1(
            &rom,
            &dense_pack,
            &topology,
            &captured_banks,
        )
        .unwrap();
        assert_eq!(catalog.generations().len(), 2);
        assert!(catalog
            .generations()
            .iter()
            .any(|g| g.origin() == CodeOrigin::BootCapture));
        assert!(catalog
            .generations()
            .iter()
            .any(|g| g.origin() == CodeOrigin::ProvenOverlay));
        // Zeroed RDRAM matches neither Overlay nor BootCapture generation -> NoGenerationMatched;
        // exact captured bytes activate BootCapture; mutating 1 bit + write-watch rejects again.
        let mut storage = vec![0u8; RDRAM_LEN];
        {
            let mem = Rdram::new(&mut storage);
            let err = catalog
                .activate_for_fetch(GuestPc::new(SLOT_VA), &mem)
                .expect_err("zeroed RDRAM must match neither Overlay nor BootCapture generation");
            assert!(
                matches!(err, GenerationLookupError::NoGenerationMatched { .. }),
                "expected NoGenerationMatched for two competing generations on zeroed RDRAM, got {err:?}"
            );
        }
        {
            let mut mem = Rdram::new(&mut storage);
            for (i, &w) in captured_words.iter().enumerate() {
                mem.store_w(u64::from(SLOT_VA) + (i as u64) * 4, w);
            }
            let activated = catalog
                .activate_for_fetch(GuestPc::new(SLOT_VA), &mem)
                .expect("exact captured bytes must activate BootCapture generation");
            let boot_capture_gen_id = catalog
                .generations()
                .iter()
                .find(|g| g.origin() == CodeOrigin::BootCapture)
                .unwrap()
                .id();
            assert_eq!(activated.entry.pc, GuestPc::new(SLOT_VA));
            assert_eq!(activated.generation, boot_capture_gen_id);
        }
        let retired = catalog
            .invalidate_physical_write(SLOT_VA & 0x1fff_ffff, (SLOT_VA & 0x1fff_ffff) + 4)
            .unwrap();
        assert_eq!(retired.len(), 1);
        {
            let mut mem = Rdram::new(&mut storage);
            mem.store_w(u64::from(SLOT_VA), captured_words[0] ^ 1);
            let err = catalog
                .activate_for_fetch(GuestPc::new(SLOT_VA), &mem)
                .expect_err("mutated RDRAM must fail live SHA-256 verification");
            assert!(
                matches!(err, GenerationLookupError::NoGenerationMatched { .. }),
                "expected NoGenerationMatched after mutation, got {err:?}"
            );
        }

        // 2. `LoadOnlyFallback` with `AdmittedOverlayArenas::Unbounded` + disjoint V1
        //    capture bank (`recovered_overlay_0` at 0x8028_0000, captured at 0x8020_0000):
        //    promotes to guarded catalog composition and passes with `u == 0`.
        let unbounded_outcome = make_overlay_outcome(0x1840, 0x8028_0000, true);
        if let fn64_discover::DiscoveryOutcome::RecoveredOverlays { ref recovery, .. } =
            unbounded_outcome
        {
            assert_eq!(
                admitted_load_only_arenas(&rom.bytes, recovery),
                AdmittedOverlayArenas::Unbounded
            );
        }
        let prepared_unbounded = prepare_rom_recompile(&rom, unbounded_outcome, Some(&receipt))
            .expect("unbounded LoadOnlyFallback must promote V1 capture to guarded catalog");
        assert_eq!(prepared_unbounded.blocking_unsupported, 0);
        assert_eq!(
            prepared_unbounded.whole_pack.schema_version,
            BLOCK_PACK_SCHEMA_V3
        );

        // 3. Negative control: under `LoadOnlyFallback` (`Unbounded`), a V1 Neutral
        //    KUSEG TLB alias of resident `boot` physical memory promotes to guarded
        //    catalog composition and MUST fail closed with `ResidentAliasConflict`
        //    (never bypassing resident `boot` physical immutability).
        let mut alias_raw = raw.clone();
        let alias_boot_words: &[u32] = &[
            0x4080_2800, // mtc0  $zero, PageMask (4 KiB pages)
            0x3c08_0020, // lui   $t0, 0x0020 (EntryHi VPN2 = 0x0020_0000)
            0x4088_5000, // mtc0  $t0, EntryHi
            0x2408_001b, // addiu $t0, $zero, 0x1b (EntryLo0: PFN=0, C=3, D=0, V=1, G=1)
            0x4088_1000, // mtc0  $t0, EntryLo0
            0x2408_0001, // addiu $t0, $zero, 0x01 (EntryLo1: invalid, G=1)
            0x4088_1800, // mtc0  $t0, EntryLo1
            0x4080_0000, // mtc0  $zero, Index (slot 0)
            0x4200_0002, // tlbwi
            0x3c08_0020, // lui   $t0, 0x0020
            0x3508_0440, // ori   $t0, $t0, 0x0440
            0x0100_0008, // jr    $t0
            0x0000_0000, // nop
        ];
        for (i, &w) in alias_boot_words.iter().enumerate() {
            put_u32(&mut alias_raw, 0x1000 + i * 4, w);
        }
        put_u32(&mut alias_raw, 0x1040, 0x2402_0077);
        put_u32(&mut alias_raw, 0x1044, 0x03e0_0008);
        put_u32(&mut alias_raw, 0x1048, 0x0000_0000);
        let alias_rom = fn64_discover::rom::normalize(&alias_raw).unwrap();
        let alias_receipt = run_deterministic_boot_capture(
            &alias_rom,
            BootCaptureConfigV1::stop_at_first_launch(2_048),
        )
        .unwrap();
        let alias_err = prepare_rom_recompile(
            &alias_rom,
            make_overlay_outcome(0x1840, 0x8028_0000, true),
            Some(&alias_receipt),
        )
        .err()
        .expect("unbounded LoadOnlyFallback promotion must reject resident boot physical alias");
        assert!(
            alias_err.contains("ResidentAliasConflict"),
            "expected ResidentAliasConflict for promoted KUSEG resident boot alias, got: {alias_err}"
        );
    }

    #[test]
    fn resident_bank_resolution_applies_cic6103_and_cic6106_load_delta() {
        let physical = vec![
            PhysicalBank {
                decoded: None,
                bank: BOOT_BANK.to_owned(),
                rom_start: 0x1000,
                rom_end: 0x1000 + 0x0008_0000,
                va_start: 0x8000_0400,
                va_end: 0x8008_0400,
            },
            PhysicalBank {
                decoded: None,
                bank: "recovered_overlay_1".to_owned(),
                rom_start: 0x0008_0000,
                rom_end: 0x000b_0000,
                va_start: 0x800f_0000,
                va_end: 0x8012_0000,
            },
        ];
        // Without CIC-6103 load_delta, raw header 0x8010_0400 falls in recovered_overlay_1.
        assert_eq!(
            resolve_resident_bank_name_for_build(
                0x8010_0400,
                fn64_runtime::Ipl3Build::Cic6102Or7101,
                &physical,
            ),
            "recovered_overlay_1"
        );
        // CIC-6103 shifts entry by -0x10_0000 -> 0x8000_0400 inside trimmed `boot`.
        assert_eq!(
            resolve_resident_bank_name_for_build(
                0x8010_0400,
                fn64_runtime::Ipl3Build::Cic6103Or7103,
                &physical,
            ),
            BOOT_BANK
        );
        // CIC-6106 shifts entry by -0x20_0000 -> 0x8000_0400 inside trimmed `boot`.
        assert_eq!(
            resolve_resident_bank_name_for_build(
                0x8020_0400,
                fn64_runtime::Ipl3Build::Cic6106Or7106,
                &physical,
            ),
            BOOT_BANK
        );
        // CIC-7102 ignores header 0x8000_0400 and hardcodes 0x8000_0480.
        let cic7102_physical = vec![
            PhysicalBank {
                decoded: None,
                bank: "low_overlay".to_owned(),
                rom_start: 0x0008_0000,
                rom_end: 0x0008_0080,
                va_start: 0x8000_0400,
                va_end: 0x8000_0480,
            },
            PhysicalBank {
                decoded: None,
                bank: BOOT_BANK.to_owned(),
                rom_start: 0x1000,
                rom_end: 0x1000 + 0x0008_0000,
                va_start: 0x8000_0480,
                va_end: 0x8008_0480,
            },
        ];
        assert_eq!(
            resolve_resident_bank_name_for_build(
                0x8000_0400,
                fn64_runtime::Ipl3Build::Cic7102,
                &cic7102_physical,
            ),
            BOOT_BANK
        );
    }

    #[test]
    fn rustc_response_file_preserves_windows_backslashes_spaces_and_rejects_newlines() {
        let args: Vec<std::ffi::OsString> = [
            "--edition=2021",
            "--extern",
            r"fn64_cpu_runtime=C:\Users\Player One\AppData\Roaming\fn64\aot-engine\rev\target\release\deps\libfn64_cpu_runtime.rlib",
            "-L",
            r"dependency=C:\Program Files\fn64\deps",
            "-o",
            r"C:\Users\Player One\Sample Game 01\game.exe",
        ]
        .into_iter()
        .map(std::ffi::OsString::from)
        .collect();
        let body = format_rustc_response_file(&args).unwrap();
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), args.len());
        assert_eq!(
            lines[2],
            r"fn64_cpu_runtime=C:\Users\Player One\AppData\Roaming\fn64\aot-engine\rev\target\release\deps\libfn64_cpu_runtime.rlib"
        );
        assert_eq!(lines[4], r"dependency=C:\Program Files\fn64\deps");
        assert_eq!(lines[6], r"C:\Users\Player One\Sample Game 01\game.exe");

        for bad in ["has\nnewline", "has\rcarriage"] {
            let err = format_rustc_response_file(&[std::ffi::OsString::from(bad)]).unwrap_err();
            assert!(err.contains("embedded newline"), "{err}");
        }
    }

    #[test]
    fn rustc_response_file_compiles_real_source_in_spaced_directory() {
        let root = TempDirGuard::create(&std::env::temp_dir(), "fn64-rsp-test").unwrap();
        let spaced = root.path().join("Sample Game 01 build");
        std::fs::create_dir(&spaced).unwrap();
        let src = spaced.join("shard 0.rs");
        std::fs::write(&src, "pub fn answer() -> u32 { 42 }\n").unwrap();
        let out = spaced.join("libshard_rsp_test.rlib");
        let rsp = spaced.join("shard.rsp");

        // Push total arg bytes past RUSTC_RESPONSE_FILE_THRESHOLD so the `@<rsp>`
        // path is exercised on Unix as well as Windows.
        let mut args: Vec<std::ffi::OsString> = vec![
            "--edition=2021".into(),
            "--crate-type=rlib".into(),
            "--crate-name".into(),
            "shard_rsp_test".into(),
        ];
        for i in 0..240 {
            args.push("-L".into());
            args.push(
                format!(
                    "dependency={}/synthetic-dep-dir-{i:04}-padding-to-exceed-threshold",
                    spaced.display()
                )
                .into(),
            );
        }
        args.push("-o".into());
        args.push(out.as_os_str().to_os_string());
        args.push(src.as_os_str().to_os_string());

        let mut command = rustc_command_with_args(&spaced, &rsp, &args).unwrap();
        let argv: Vec<std::ffi::OsString> = command.get_args().map(ToOwned::to_owned).collect();
        let mut expected_at = std::ffi::OsString::from("@");
        expected_at.push(&rsp);
        assert_eq!(argv, vec![expected_at]);
        assert!(rsp.is_file());

        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "rustc @rsp failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(out.is_file());
    }

    #[test]
    fn windows_shard_and_driver_paths_stay_strictly_below_max_path_guard() {
        let rom_sha = "a".repeat(64);
        let revision = "b".repeat(40);
        let rev_dir = &revision[..10];
        let shard_hash = "c".repeat(64);
        let rlib = shard_rlib_filename(&shard_hash);
        let fp = field_probe::FIELD_PROBE_TEMP_PREFIX;

        for appdata_root in [
            r"C:\Users\very_long_windows_user_name\AppData\Roaming\fn64",
            r"C:\Users\very_long_windows_user_name_01\AppData\Roaming\fn64",
        ] {
            let old_shard_rlib = format!(
                r"{appdata_root}\aot-cache\{rom_sha}\scratch\{revision}\fn64-rom-recompile-rlib-cache-v1\libfn64_shard_{shard_hash}.rlib"
            );
            let new_shard_rlib = format!(
                r"{appdata_root}\aot-cache\{rom_sha}\s\{rev_dir}\{RLIB_CACHE_DIR_NAME}\{rlib}"
            );
            let new_shard_sidecar = format!("{new_shard_rlib}.sha256");
            let new_staged_rlib = format!(
                r"{appdata_root}\aot-cache\{rom_sha}\s\{rev_dir}\{RLIB_CACHE_DIR_NAME}\{SHARD_STAGING_PREFIX}-999999-99\{rlib}"
            );
            let c_obj = c_object::shard_object_filename(&shard_hash, "obj");
            let new_shard_obj = format!(
                r"{appdata_root}\aot-cache\{rom_sha}\s\{rev_dir}\{RLIB_CACHE_DIR_NAME}\{c_obj}"
            );
            let new_shard_obj_sidecar = format!("{new_shard_obj}.sha256");
            let new_staged_obj = format!(
                r"{appdata_root}\aot-cache\{rom_sha}\s\{rev_dir}\{RLIB_CACHE_DIR_NAME}\{}-999999-99\shard.obj",
                c_object::C_SHARD_STAGING_PREFIX
            );
            let driver_natvis = format!(
                r"{appdata_root}\aot-cache\{rom_sha}\.b-999999-99\{fp}-999999-99\generated_runner-0.natvis"
            );
            let driver_exe = format!(
                r"{appdata_root}\aot-cache\{rom_sha}\.b-999999-99\{fp}-999999-99\generated_runner.exe"
            );

            assert!(
                old_shard_rlib.len() - new_shard_rlib.len() >= 110,
                "expected >= 110 char reduction, got {} -> {}",
                old_shard_rlib.len(),
                new_shard_rlib.len()
            );
            for (label, path) in [
                ("shard .rlib", &new_shard_rlib),
                ("shard .rlib.sha256", &new_shard_sidecar),
                ("staged shard .rlib", &new_staged_rlib),
                ("shard .obj", &new_shard_obj),
                ("shard .obj.sha256", &new_shard_obj_sidecar),
                ("staged shard .obj", &new_staged_obj),
                ("driver .natvis", &driver_natvis),
                ("driver .exe", &driver_exe),
            ] {
                assert!(
                    path.len() < 220,
                    "{label} exceeded 220-char Windows MAX_PATH guard ({} chars): {path}",
                    path.len()
                );
            }
        }
    }

    #[test]
    fn boot_stage2_evaluated_bank_plans_native_overlay_end_to_end() {
        use fn64_discover::facts::{
            function_entry_subject, BankAddr, CandidateDetector, Fact, FactDb,
            FunctionEntryEvidence, ProofState, RomAddressSpace,
        };

        const BOOT_START: u32 = 0x8030_0000;
        const STAGE2_START: u32 = 0x8000_0400;
        const STAGE2_ROM: u32 = 0x0010_2000;
        const NOP: u32 = 0x0000_0000;
        const JR_RA: u32 = 0x03e0_0008;

        let i_type = |op: u32, rs: u32, rt: u32, imm: i16| -> u32 {
            (op << 26) | (rs << 21) | (rt << 16) | (imm as u16 as u32)
        };
        let r_type = |rs: u32, rt: u32, rd: u32, funct: u32| -> u32 {
            (rs << 21) | (rt << 16) | (rd << 11) | funct
        };
        let emit_const = |out: &mut Vec<u32>, reg: u32, val: u32| {
            out.push(i_type(0x0f, 0, reg, (val >> 16) as i16));
            out.push(i_type(0x0d, reg, reg, (val & 0xffff) as i16));
        };

        // Boot stub copies 0x400 bytes of stage-2 from ROM 0x10_2000 to
        // 0x8000_0400 via raw PI_WR_LEN DMA and transfers via `jalr $t9`.
        let mut boot = Vec::new();
        emit_const(&mut boot, 8, 0xa460_0000);
        emit_const(&mut boot, 9, 0x0000_0400);
        boot.push(i_type(0x2b, 8, 9, 0x00));
        emit_const(&mut boot, 9, 0x1000_0000 + STAGE2_ROM);
        boot.push(i_type(0x2b, 8, 9, 0x04));
        boot.push(i_type(0x0d, 0, 9, 0x03ff)); // 0x400 bytes
        boot.push(i_type(0x2b, 8, 9, 0x0c)); // PI_WR_LEN
        emit_const(&mut boot, 25, STAGE2_START);
        boot.push(r_type(25, 0, 31, 0x09)); // jalr $ra, $t9
        boot.push(NOP);
        boot.push(JR_RA);
        boot.push(NOP);

        // Stage-2: enough valid functions/transfers to pass native overlay code-page planning.
        let mut stage2 = vec![NOP; 0x100];
        for func in 0..8usize {
            let base = func * 16;
            stage2[base] = i_type(0x09, 2, 0, (func as i16) + 1);
            stage2[base + 1] = JR_RA;
            stage2[base + 2] = NOP;
        }
        // Entry at STAGE2_START calls func 1 then returns.
        stage2[0] = (0x03u32 << 26) | (((STAGE2_START + 0x40) >> 2) & 0x03ff_ffff);
        stage2[1] = NOP;
        stage2[2] = JR_RA;
        stage2[3] = NOP;

        let mut raw = vec![0u8; 0x0010_4000];
        raw[0..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        raw[8..12].copy_from_slice(&BOOT_START.to_be_bytes());
        for (idx, &w) in boot.iter().enumerate() {
            let off = 0x1000 + idx * 4;
            raw[off..off + 4].copy_from_slice(&w.to_be_bytes());
        }
        for (idx, &w) in stage2.iter().enumerate() {
            let off = STAGE2_ROM as usize + idx * 4;
            raw[off..off + 4].copy_from_slice(&w.to_be_bytes());
        }
        let rom = fn64_discover::normalize(&raw).unwrap();

        let mut facts = FactDb::new();
        let mapping = facts.insert(Fact::RomMapping {
            bank: BOOT_BANK.to_owned(),
            rom_space: RomAddressSpace::Physical,
            rom_start: 0x1000,
            rom_end: 0x0010_1000,
            va_start: BOOT_START,
            va_end: BOOT_START + 0x0010_0000,
        });
        facts
            .conclude(
                format!("bank:{BOOT_BANK}"),
                ProofState::Proven,
                vec![mapping],
                "synthetic_boot",
            )
            .unwrap();
        let entry = BankAddr::new(BOOT_BANK, BOOT_START);
        let claim = facts.insert(Fact::FunctionEntryClaim {
            target: entry.clone(),
            detector: CandidateDetector::HardwareEntrypoint,
            evidence: FunctionEntryEvidence::RomHeaderEntrypoint,
            proposed_state: ProofState::Proven,
        });
        facts
            .conclude(
                function_entry_subject(&entry),
                ProofState::Proven,
                vec![mapping, claim],
                "synthetic_boot_entry",
            )
            .unwrap();

        let prepared = prepare_rom_recompile(
            &rom,
            fn64_discover::DiscoveryOutcome::BootBankOnly { facts },
            None,
        )
        .expect("cold stage-2 prepare must succeed");
        assert_eq!(prepared.blocking_unsupported, 0);
        assert_eq!(prepared.materialized.len(), 2);

        let resident = prepared
            .materialized
            .iter()
            .find(|bank| bank.bank == prepared.resident)
            .expect("resident bank");
        let plan = overlay_banks::plan(&overlay_banks::OverlayPlanInput {
            rom: &rom,
            physical: &prepared.physical,
            resident,
            materialized: &prepared.materialized,
            text: &prepared.overlay_text,
        })
        .expect("native overlay planning must accept evaluated stage-2 banks");
        assert!(
            !plan.images.is_empty(),
            "native overlay plan must emit at least one stage-2 image"
        );
        assert!(plan
            .images
            .iter()
            .all(|image| image.bank.bank.starts_with("evaluated_boot_stage2_")));
    }

    #[test]
    fn gnullvm_driver_link_args_select_bundled_rust_lld_and_self_contained_without_clang() {
        let sysroot = Path::new("/data/toolchains/rustc-1.100.0-x86_64-pc-windows-gnullvm");
        let bundled_rust_lld = sysroot
            .join("lib")
            .join("rustlib")
            .join("x86_64-pc-windows-gnullvm")
            .join("bin")
            .join("rust-lld.exe");
        let driver_flags = ["--edition=2021", "-C", "opt-level=2"];
        let runtime_args = vec![
            std::ffi::OsString::from("--extern"),
            std::ffi::OsString::from("fn64_shell_play=target/libfn64_shell_play.rlib"),
        ];
        let shards = vec![PathBuf::from("shard_0.rlib")];
        let bin = Path::new("generated_runner.exe");
        let src = Path::new("generated_runner.rs");

        // 1. Official Rust 1.100.0 layout (`lib/rustlib/<triple>/bin/rust-lld.exe`)
        //    selects `-C linker-flavor=ld.lld -C linker=<rust-lld.exe> -C link-self-contained=yes`.
        let argv = build_driver_link_args(
            &driver_flags,
            &runtime_args,
            &shards,
            bin,
            src,
            "x86_64-pc-windows-gnullvm",
            Some(sysroot),
            |p| p == bundled_rust_lld,
        );
        let strs: Vec<String> = argv
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let expected_linker = format!("linker={}", bundled_rust_lld.display());
        assert!(strs.windows(2).any(|w| w == ["-C", "linker-flavor=ld.lld"]), "{strs:?}");
        assert!(strs.windows(2).any(|w| w == ["-C", expected_linker.as_str()]), "{strs:?}");
        assert!(strs.windows(2).any(|w| w == ["-C", "link-self-contained=yes"]), "{strs:?}");

        // 2. `gcc-ld/ld.lld.exe` only -> selects `-C linker-flavor=ld` (NOT `ld.lld`,
        //    because the `gcc-ld/ld.lld` wrapper already passes `-flavor gnu` internally).
        let gcc_ld_wrapper = sysroot
            .join("lib")
            .join("rustlib")
            .join("x86_64-pc-windows-gnullvm")
            .join("bin")
            .join("gcc-ld")
            .join("ld.lld.exe");
        let wrapper_argv = build_driver_link_args(
            &driver_flags,
            &runtime_args,
            &shards,
            bin,
            src,
            "x86_64-pc-windows-gnullvm",
            Some(sysroot),
            |p| p == gcc_ld_wrapper,
        );
        let wrapper_strs: Vec<String> = wrapper_argv
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let expected_wrapper = format!("linker={}", gcc_ld_wrapper.display());
        assert!(wrapper_strs.windows(2).any(|w| w == ["-C", "linker-flavor=ld"]), "{wrapper_strs:?}");
        assert!(
            wrapper_strs.windows(2).any(|w| w == ["-C", expected_wrapper.as_str()]),
            "{wrapper_strs:?}"
        );
        assert!(
            wrapper_strs.windows(2).any(|w| w == ["-C", "link-self-contained=yes"]),
            "{wrapper_strs:?}"
        );

        // 3. Fallback when sysroot files are not directly visible -> `rust-lld.exe` via rustc PATH.
        let fallback_argv = build_driver_link_args(
            &driver_flags,
            &runtime_args,
            &shards,
            bin,
            src,
            "x86_64-pc-windows-gnullvm",
            Some(sysroot),
            |_| false,
        );
        let fallback_strs: Vec<String> = fallback_argv
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(fallback_strs.windows(2).any(|w| w == ["-C", "linker-flavor=ld.lld"]), "{fallback_strs:?}");
        assert!(fallback_strs.windows(2).any(|w| w == ["-C", "linker=rust-lld.exe"]), "{fallback_strs:?}");
        assert!(
            fallback_strs.windows(2).any(|w| w == ["-C", "link-self-contained=yes"]),
            "{fallback_strs:?}"
        );

        // 4. Explicit caller linker override is preserved without duplicate flags.
        let explicit_override = vec![
            std::ffi::OsString::from("-C"),
            std::ffi::OsString::from("linker=custom-lld.exe"),
        ];
        let override_argv = build_driver_link_args(
            &driver_flags,
            &explicit_override,
            &shards,
            bin,
            src,
            "x86_64-pc-windows-gnullvm",
            Some(sysroot),
            |p| p == bundled_rust_lld,
        );
        let override_strs: Vec<String> = override_argv
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(!override_strs.iter().any(|s| s == "link-self-contained=yes"), "{override_strs:?}");

        // 5. Zero impact on macOS, Linux, and Windows MSVC hosts.
        for host in [
            "aarch64-apple-darwin",
            "x86_64-apple-darwin",
            "x86_64-unknown-linux-gnu",
            "x86_64-pc-windows-msvc",
        ] {
            let native_argv = build_driver_link_args(
                &driver_flags,
                &runtime_args,
                &shards,
                bin,
                src,
                host,
                Some(sysroot),
                |_| true,
            );
            let native_strs: Vec<String> = native_argv
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            assert!(
                !native_strs.iter().any(|s| s.starts_with("linker-flavor=")
                    || s.starts_with("linker=")
                    || s.starts_with("link-self-contained=")),
                "unexpected gnullvm linker flags on {host}: {native_strs:?}"
            );
        }

        // 6. Explicit `--target x86_64-pc-windows-gnullvm` activates self-contained flags even on non-gnullvm host.
        let cross_args = vec![
            std::ffi::OsString::from("--target"),
            std::ffi::OsString::from("x86_64-pc-windows-gnullvm"),
        ];
        let cross_argv = build_driver_link_args(
            &driver_flags,
            &cross_args,
            &shards,
            bin,
            src,
            "x86_64-pc-windows-msvc",
            Some(sysroot),
            |p| p == bundled_rust_lld,
        );
        let cross_strs: Vec<String> = cross_argv
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(cross_strs.windows(2).any(|w| w == ["-C", "link-self-contained=yes"]), "{cross_strs:?}");
        assert_eq!(
            parse_rustc_host_triple("rustc 1.100.0 (abc)\nbinary: rustc\nhost: x86_64-pc-windows-gnullvm\n"),
            Some("x86_64-pc-windows-gnullvm".to_owned())
        );
    }

    #[test]
    fn kuseg_tlb_boot_stage2_prepares_cleanly_and_excludes_from_direct_mapped_native_overlays() {
        use fn64_discover::facts::{
            function_entry_subject, BankAddr, CandidateDetector, Fact, FactDb,
            FunctionEntryEvidence, ProofState, RomAddressSpace,
        };

        const BOOT_START: u32 = 0x8030_0000;
        const STAGE2_PHYS: u32 = 0x0000_0400;
        const STAGE2_KUSEG: u32 = 0x0010_0400;
        const STAGE2_ROM: u32 = 0x0010_2000;
        const NOP: u32 = 0x0000_0000;
        const JR_RA: u32 = 0x03e0_0008;
        const TLBWI: u32 = 0x4200_0002;

        fn i_type(op: u32, rs: u32, rt: u32, imm: i16) -> u32 {
            (op << 26) | (rs << 21) | (rt << 16) | (imm as u16 as u32)
        }
        fn r_type(rs: u32, rt: u32, rd: u32, shamt: u32, funct: u32) -> u32 {
            (rs << 21) | (rt << 16) | (rd << 11) | (shamt << 6) | funct
        }
        fn emit_const(out: &mut Vec<u32>, reg: u32, val: u32) {
            out.push(i_type(0x0f, 0, reg, (val >> 16) as i16));
            out.push(i_type(0x0d, reg, reg, (val & 0xffff) as i16));
        }
        fn mtc0(rt: u32, cop0d: u32) -> u32 {
            (0x10 << 26) | (0x04 << 21) | (rt << 16) | (cop0d << 11)
        }

        let stage2 = vec![
            i_type(0x09, 29, 29, -0x18),
            i_type(0x2b, 29, 31, 0x14),
            i_type(0x09, 2, 0, 11),
            i_type(0x23, 29, 31, 0x14),
            JR_RA,
            i_type(0x09, 29, 29, 0x18),
        ];

        let mut boot = Vec::new();
        // Park slots 0..=30 invalid in KSEG0.
        boot.push(mtc0(0, 5)); // PageMask = 0
        boot.push(i_type(0x0f, 0, 9, 0x8000u16 as i16));
        boot.push(mtc0(9, 10)); // EntryHi = 0x8000_0000
        boot.push(mtc0(0, 2)); // EntryLo0 = 0
        boot.push(mtc0(0, 3)); // EntryLo1 = 0
        emit_const(&mut boot, 4, 30);
        let loop_idx = boot.len();
        boot.push(mtc0(4, 0));
        boot.push(NOP);
        boot.push(TLBWI);
        boot.push(NOP);
        let back = (loop_idx as i32 - (boot.len() as i32 + 1)) as i16;
        boot.push(i_type(0x05, 4, 0, back));
        boot.push(i_type(0x09, 4, 4, -1));
        // Map slot 31: 0x0010_0000..0x0020_0000 -> phys 0..0x0010_0000 (Global+Valid).
        emit_const(&mut boot, 4, 31);
        emit_const(&mut boot, 5, 0x001f_e000);
        emit_const(&mut boot, 6, 0);
        emit_const(&mut boot, 10, 0x0000_0001);
        emit_const(&mut boot, 11, 0x0000_001f);
        boot.push(mtc0(4, 0));
        boot.push(mtc0(5, 5));
        boot.push(mtc0(6, 10));
        boot.push(mtc0(10, 2));
        boot.push(mtc0(11, 3));
        boot.push(NOP);
        boot.push(TLBWI);
        boot.push(NOP);
        // PI DMA stage2 into physical 0x0000_0400 and jump to KUSEG 0x0010_0400.
        emit_const(&mut boot, 8, 0xa460_0000);
        emit_const(&mut boot, 9, STAGE2_PHYS);
        emit_const(&mut boot, 10, 0x1000_0000 + STAGE2_ROM);
        emit_const(&mut boot, 11, (stage2.len() * 4 - 1) as u32);
        boot.push(i_type(0x2b, 8, 9, 0x00));
        boot.push(i_type(0x2b, 8, 10, 0x04));
        boot.push(i_type(0x2b, 8, 11, 0x0c));
        emit_const(&mut boot, 1, STAGE2_KUSEG);
        boot.push(r_type(1, 0, 31, 0, 0x09)); // jalr $ra, $at
        boot.push(NOP);
        boot.push(JR_RA);
        boot.push(NOP);

        let mut raw = vec![0u8; STAGE2_ROM as usize + stage2.len() * 4 + 0x1000];
        raw[0..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        raw[8..12].copy_from_slice(&BOOT_START.to_be_bytes());
        for (idx, &w) in boot.iter().enumerate() {
            let off = 0x1000 + idx * 4;
            raw[off..off + 4].copy_from_slice(&w.to_be_bytes());
        }
        for (idx, &w) in stage2.iter().enumerate() {
            let off = STAGE2_ROM as usize + idx * 4;
            raw[off..off + 4].copy_from_slice(&w.to_be_bytes());
        }
        let rom = fn64_discover::normalize(&raw).unwrap();

        let mut facts = FactDb::new();
        let mapping = facts.insert(Fact::RomMapping {
            bank: BOOT_BANK.to_owned(),
            rom_space: RomAddressSpace::Physical,
            rom_start: 0x1000,
            rom_end: 0x0010_1000,
            va_start: BOOT_START,
            va_end: BOOT_START + 0x0010_0000,
        });
        facts
            .conclude(
                format!("bank:{BOOT_BANK}"),
                ProofState::Proven,
                vec![mapping],
                "synthetic_boot",
            )
            .unwrap();
        let entry = BankAddr::new(BOOT_BANK, BOOT_START);
        let claim = facts.insert(Fact::FunctionEntryClaim {
            target: entry.clone(),
            detector: CandidateDetector::HardwareEntrypoint,
            evidence: FunctionEntryEvidence::RomHeaderEntrypoint,
            proposed_state: ProofState::Proven,
        });
        facts
            .conclude(
                function_entry_subject(&entry),
                ProofState::Proven,
                vec![mapping, claim],
                "synthetic_boot_entry",
            )
            .unwrap();

        let prepared = prepare_rom_recompile(
            &rom,
            fn64_discover::DiscoveryOutcome::BootBankOnly { facts },
            None,
        )
        .expect("cold KUSEG stage-2 prepare must succeed");
        assert_eq!(prepared.blocking_unsupported, 0);
        assert_eq!(prepared.materialized.len(), 2);
        assert!(prepared
            .materialized
            .iter()
            .any(|b| b.bank == "evaluated_boot_stage2_00100400"));

        let resident = prepared
            .materialized
            .iter()
            .find(|bank| bank.bank == prepared.resident)
            .expect("resident bank");
        let plan = overlay_banks::plan(&overlay_banks::OverlayPlanInput {
            rom: &rom,
            physical: &prepared.physical,
            resident,
            materialized: &prepared.materialized,
            text: &prepared.overlay_text,
        })
        .expect("native overlay planning must handle TLB-mapped stage-2 safely");
        assert!(
            plan.images.is_empty(),
            "TLB-mapped KUSEG stage-2 must NOT enter direct-mapped GeneratedOverlaysV1 without live TLB verification"
        );
        assert!(
            plan.excluded
                .contains(&overlay_banks::OverlayExclusion::NotDirectMapped),
            "expected NotDirectMapped exclusion for TLB-mapped KUSEG stage-2, got: {:?}",
            plan.excluded
        );
    }
}
