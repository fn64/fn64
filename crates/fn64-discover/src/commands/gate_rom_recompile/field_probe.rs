//! Link the gate's live-word-checked bank dispatchers to a host library: the
//! K10 field loop, or the desktop shell.

use super::c_object::{self, DetectedCompiler};
use super::overlay_banks::candidates::{capture_candidates, observed_candidates, CandidateRules};
use super::overlay_banks::{self, OverlayPlan, OverlayPlanInput};
use super::{
    cargo_artifacts, compile_shards, driver_cache, link_driver, plan_compile_units_for_field,
    prepare_rom_recompile, render_bank_dispatchers, update_len_prefixed, BankShard, BuildProfile,
    CompileUnit, MaterializedPackedBank, TempDirGuard, COMPILER_KILLED, MAX_ROM_BYTES,
};
use fn64_cpu_runtime::{CodeOrigin, ObservedPlanLimits, ObservedPlanV1};
use fn64_discover::boot_capture::{validate_boot_capture_receipt, BootCaptureReceiptV1};
use fn64_discover::observed_store::{load_observed_plan_and_blobs, LoadedObservedStore};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::time::Instant;

use crate::commands::build_aot_probe::{
    Args, Host, OverlayPolicy, ResolvedShardBackend, ShardBackend,
};

const BUILD_SCHEMA: &str = "fn64.aot-probe.build.v1";
const STAGE_SCHEMA: &str = "fn64.aot-probe.stage.v1";
pub(super) const FIELD_PROBE_TEMP_PREFIX: &str = "fp";

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
enum Refusal {
    BootCaptureNotSupported,
    RomTooLarge {
        bytes: u64,
        limit: u64,
    },
    DiscoveryRejected,
    PreparationRejected,
    UnsupportedDestinations {
        count: u64,
    },
    UnreachedOverlays {
        composed_banks: usize,
    },
    MultipleBanks {
        composed_banks: usize,
        emitted_banks: usize,
    },
    MissingResidentBank,
    NonresidentBank,
}

enum BuildError {
    Refused(Refusal, String),
    Failed(String),
}

impl From<String> for BuildError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

impl From<Refusal> for BuildError {
    fn from(reason: Refusal) -> Self {
        let message = format!("field probe refused: {reason:?}");
        Self::Refused(reason, message)
    }
}

fn capture_rules(args: &Args) -> CandidateRules {
    CandidateRules {
        words: args.capture_words.unwrap_or(CandidateRules::CAPTURE.words),
        images: args
            .capture_images
            .unwrap_or(CandidateRules::CAPTURE.images),
    }
}

fn observed_rules(args: &Args, plan: &ObservedPlanV1) -> CandidateRules {
    CandidateRules {
        words: args.observed_words.unwrap_or(plan.word_limit),
        images: args.observed_images.unwrap_or(plan.image_limit),
    }
}

fn observed_limits_override(args: &Args) -> Option<ObservedPlanLimits> {
    if args.observed_words.is_none() && args.observed_images.is_none() {
        return None;
    }
    let defaults = ObservedPlanLimits::default();
    Some(ObservedPlanLimits {
        word_limit: args.observed_words.unwrap_or(defaults.word_limit),
        image_limit: args.observed_images.unwrap_or(defaults.image_limit),
        ..defaults
    })
}

/// Deterministic SHA-256 over the validated boot-capture receipt's metadata,
/// bank layout, bank content digests, and executed roots.
fn receipt_digest_hex(receipt: &BootCaptureReceiptV1) -> String {
    let mut hasher = Sha256::new();
    update_len_prefixed(&mut hasher, b"fn64.boot-capture-identity.v1");
    update_len_prefixed(&mut hasher, receipt.schema.as_bytes());
    update_len_prefixed(&mut hasher, receipt.normalized_rom_sha256.as_bytes());
    hasher.update(receipt.instruction_budget.to_be_bytes());
    hasher.update(receipt.retired_instructions.to_be_bytes());
    hasher.update([receipt.rsp_launch_policy.identity_tag()]);
    hasher.update(receipt.rsp_modeled_tasks.to_be_bytes());
    let schedule_tag = receipt.input_schedule.identity_tag();
    match receipt.vi_cadence {
        // Legacy-cadence identities are unchanged: no byte for a neutral
        // receipt, the schedule tag alone for a scripted one.
        fn64_discover::boot_capture::BootCaptureViCadenceV2::Legacy33600 => {
            if !receipt.input_schedule.is_neutral() {
                hasher.update([schedule_tag]);
            }
        }
        // The high bit keeps the cadence byte apart from every schedule tag.
        fn64_discover::boot_capture::BootCaptureViCadenceV2::Realistic250k => {
            hasher.update([0x81, schedule_tag]);
        }
    }
    hasher.update((receipt.banks.len() as u64).to_be_bytes());
    for bank in &receipt.banks {
        update_len_prefixed(&mut hasher, bank.bank.as_bytes());
        hasher.update(bank.va_start.to_be_bytes());
        hasher.update(bank.va_end.to_be_bytes());
        hasher.update(bank.physical_start.to_be_bytes());
        update_len_prefixed(&mut hasher, bank.bytes_sha256.as_bytes());
        let mut sorted_roots = bank.seed_roots.clone();
        sorted_roots.sort_unstable();
        sorted_roots.dedup();
        hasher.update((sorted_roots.len() as u64).to_be_bytes());
        for root in sorted_roots {
            hasher.update(root.to_be_bytes());
        }
    }
    format!("{:x}", hasher.finalize())
}

fn capture_identity(args: &Args, receipt: Option<&BootCaptureReceiptV1>) -> String {
    match receipt {
        Some(receipt) => {
            let rules = capture_rules(args);
            format!(
                "receipt:{}:{}:{}",
                rules.words,
                rules.images,
                receipt_digest_hex(receipt)
            )
        }
        None => "none".to_owned(),
    }
}

/// Add what the build is a build by, under names nothing else in `record` may
/// use. fn64-shell stores a game only if all of them are what it asked for.
fn with_identity(
    mut record: Value,
    args: &Args,
    receipt: Option<&BootCaptureReceiptV1>,
    observed_plan: Option<&ObservedPlanV1>,
    revision: &str,
    dirty: &str,
) -> Value {
    let capture = capture_identity(args, receipt);
    for (name, value) in [
        ("timing_revision", fn64_runtime::TimingRevision::PLAY.name()),
        ("fn64_sha", revision),
        ("dirty", dirty),
        ("profile", &args.profile.name()),
        ("overlay_policy", args.overlays.name()),
        ("capture", capture.as_str()),
    ] {
        let fields = record.as_object_mut().expect("a build record");
        let taken = fields.insert(name.to_owned(), value.into());
        assert!(taken.is_none(), "a build record names {name} twice");
    }
    if let Some(plan) = observed_plan {
        let fields = record.as_object_mut().expect("a build record");
        let taken = fields.insert(
            "observed_plan_digest".to_owned(),
            plan.plan_sha256.clone().into(),
        );
        assert!(
            taken.is_none(),
            "a build record names observed_plan_digest twice"
        );
    }
    record
}

fn stage_record(name: &str) -> Value {
    json!({"schema": STAGE_SCHEMA, "stage": name})
}

fn failure_record(profile: BuildProfile, error: BuildError) -> (Value, String) {
    // Keep paths, compiler diagnostics and ROM-derived messages out of census rows.
    let (status, refusal, message) = match error {
        BuildError::Refused(reason, detail) => ("refused", Some(reason), detail),
        BuildError::Failed(detail) if detail.starts_with(COMPILER_KILLED) => {
            ("interrupted", None, detail)
        }
        BuildError::Failed(detail) => ("error", None, detail),
    };
    let report = json!({
        "schema": BUILD_SCHEMA,
        "status": status,
        "refusal": refusal,
        "profile": profile.name(),
        "fn64_sha": option_env!("FN64_BUILD_SHA").unwrap_or("unstamped"),
        "dirty": option_env!("FN64_BUILD_DIRTY").unwrap_or("unknown"),
    });
    (report, message)
}

/// Strip Windows `\\?\` verbatim prefixes emitted by `Path::canonicalize` so
/// downstream `rustc` (`-o`, `--remap-path-prefix`) and MSVC `link.exe` never
/// see extended-length paths they mishandle.
fn strip_windows_verbatim_prefix(path: std::path::PathBuf) -> std::path::PathBuf {
    #[cfg(windows)]
    {
        if let Some(text) = path.to_str() {
            if let Some(stripped) = strip_verbatim_prefix_str(text) {
                return std::path::PathBuf::from(stripped);
            }
        }
    }
    path
}

#[cfg(any(windows, test))]
fn strip_verbatim_prefix_str(text: &str) -> Option<String> {
    if let Some(unc) = text
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| text.strip_prefix(r"\\?\unc\"))
    {
        return Some(format!(r"\\{unc}"));
    }
    text.strip_prefix(r"\\?\").map(str::to_owned)
}

fn resolve_shard_backend_with<F>(
    requested: ShardBackend,
    overlays: OverlayPolicy,
    driver_cache: bool,
    timing_is_block: bool,
    probe: F,
) -> Result<(ResolvedShardBackend, Option<DetectedCompiler>), String>
where
    F: FnOnce() -> Result<DetectedCompiler, String>,
{
    match requested {
        ShardBackend::Rust => Ok((ResolvedShardBackend::Rust, None)),
        ShardBackend::C => {
            if !timing_is_block {
                return Err("C shards require the Block timing revision".to_owned());
            }
            let compiler = probe()?;
            Ok((ResolvedShardBackend::C, Some(compiler)))
        }
        ShardBackend::Auto => {
            if overlays != OverlayPolicy::Native || driver_cache || !timing_is_block {
                return Ok((ResolvedShardBackend::Rust, None));
            }
            match probe() {
                Ok(compiler) => Ok((ResolvedShardBackend::C, Some(compiler))),
                Err(_) => Ok((ResolvedShardBackend::Rust, None)),
            }
        }
    }
}

pub(in crate::commands) fn build(args: Args, requested_backend: ShardBackend) -> Result<(), String> {
    match build_impl(&args, requested_backend) {
        Ok(report) => {
            println!("{report}");
            Ok(())
        }
        Err(error) => {
            let (report, message) = failure_record(args.profile, error);
            println!("{report}");
            Err(message)
        }
    }
}

fn build_impl(args: &Args, requested_backend: ShardBackend) -> Result<Value, BuildError> {
    let started = Instant::now();
    if std::env::var_os("FN64_BOOT_CAPTURE_RECEIPT").is_some() {
        return Err(BuildError::Refused(
            Refusal::BootCaptureNotSupported,
            "field probe requires cold discovery; unset FN64_BOOT_CAPTURE_RECEIPT".into(),
        ));
    }
    let revision = option_env!("FN64_BUILD_SHA").ok_or_else(|| {
        "build fn64-discover with scripts/build-aot-gate.sh to stamp its revision".to_owned()
    })?;
    let dirty =
        option_env!("FN64_BUILD_DIRTY").ok_or_else(|| "missing build tree state".to_owned())?;
    if args.driver_cache {
        driver_cache::check_revision(revision, dirty, option_env!("FN64_AOT_CACHE_REVISION"))?;
    }
    let parent = args
        .out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = parent
        .canonicalize()
        .map(strip_windows_verbatim_prefix)
        .map_err(|e| format!("probe output directory: {e}"))?;
    // A build may outlive the checkout it came from; then nothing can be in it.
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let root = strip_windows_verbatim_prefix(root.canonicalize().unwrap_or(root));
    if parent.starts_with(&root) || args.out.exists() {
        return Err(BuildError::Failed(
            "choose a new field probe output outside the checkout".into(),
        ));
    }
    let records = fs::read_to_string(&args.probe_artifacts)
        .map_err(|e| format!("reading K10 build records: {e}"))?;
    let link = cargo_artifacts::host_link_args_in(
        &records,
        args.host,
        args.probe_artifacts.parent(),
    )?;
    let stage = |name: &str| {
        if args.progress {
            println!("{}", stage_record(name));
        }
    };
    stage("discovering");
    let size = fs::metadata(&args.rom)
        .map_err(|e| format!("reading ROM metadata: {e}"))?
        .len();
    if size > MAX_ROM_BYTES {
        return Err(Refusal::RomTooLarge {
            bytes: size,
            limit: MAX_ROM_BYTES,
        }
        .into());
    }
    let read_start = Instant::now();
    let bytes = fs::read(&args.rom).map_err(|e| format!("reading ROM: {e}"))?;
    let rom_read_secs = read_start.elapsed().as_secs_f64();
    let discovery_options = fn64_discover::AutoDiscoveryOptions {
        limits: fn64_discover::AutoDiscoveryLimits::default(),
        candidate_concurrency: super::shard_compile_jobs()?,
    };
    let detailed =
        fn64_discover::run_discovery_auto_with_options_detailed(&bytes, discovery_options)
            .map_err(|e| {
                BuildError::Refused(
                    Refusal::DiscoveryRejected,
                    format!("automatic discovery rejected the ROM: {e:?}"),
                )
            })?;
    let facts = detailed.facts();
    let functions = facts
        .facts()
        .iter()
        .filter_map(|fact| {
            let fn64_discover::Fact::FunctionEntryClaim { target, .. } = fact else {
                return None;
            };
            let subject = fn64_discover::facts::function_entry_subject(target);
            (facts.conclusion(&subject)?.state == fn64_discover::ProofState::Proven)
                .then_some(subject)
        })
        .collect::<BTreeSet<_>>()
        .len();
    let selected_strategy = detailed.selected();
    let rom = detailed.rom;
    let discovery_timings = detailed.timings;
    let prepared = prepare_rom_recompile(&rom, detailed.outcome, None)
        .map_err(|e| BuildError::Refused(Refusal::PreparationRejected, e))?;
    let prepare_timings = prepared.timings;
    if args.overlays == OverlayPolicy::Refuse && prepared.board.unsupported != 0 {
        return Err(Refusal::UnsupportedDestinations {
            count: prepared.board.unsupported,
        }
        .into());
    }
    let overlay_plan_start = Instant::now();
    let mut plan = if selected_strategy == fn64_discover::DiscoveryStrategy::ElfBoot {
        overlay_banks::plan_elf(
            &rom,
            &prepared.physical,
            &prepared.materialized,
            args.overlays == OverlayPolicy::Native,
        )?
    } else {
        let bank = resident_bank(
            prepared.composed_bank_count,
            &prepared.resident,
            &prepared.materialized,
            args.overlays,
        )?;
        match args.overlays {
            OverlayPolicy::Native => overlay_banks::plan(&OverlayPlanInput {
                rom: &rom,
                physical: &prepared.physical,
                resident: bank,
                materialized: &prepared.materialized,
                text: &prepared.overlay_text,
            })?,
            OverlayPolicy::Refuse | OverlayPolicy::Dynamic => OverlayPlan::resident_only(bank),
        }
    };
    let overlay_plan_secs = overlay_plan_start.elapsed().as_secs_f64();
    let mut observed_load_secs = 0.0;
    let mut observed_plan_secs = 0.0;
    let mut observed_store: Option<LoadedObservedStore> = None;
    if let Some(store_dir) = &args.observed_store {
        let load_start = Instant::now();
        let loaded = load_observed_plan_and_blobs(
            store_dir,
            &rom.sha256,
            observed_limits_override(args),
        )
        .map_err(|e| {
            BuildError::Failed(format!(
                "loading observed code store {}: {e}",
                store_dir.display()
            ))
        })?;
        observed_load_secs = load_start.elapsed().as_secs_f64();

        let plan_start = Instant::now();
        let (candidates, initial_left_out) =
            observed_candidates(&loaded.plan, &loaded.page_bytes);
        let rules = observed_rules(args, &loaded.plan);
        plan.add_candidates(&rom, &candidates, initial_left_out, rules)?;
        observed_plan_secs = plan_start.elapsed().as_secs_f64();
        observed_store = Some(loaded);
    }
    let mut capture_load_secs = 0.0;
    let mut capture_plan_secs = 0.0;
    let mut capture_receipt: Option<BootCaptureReceiptV1> = None;
    if let Some(receipt_path) = &args.boot_capture {
        let load_start = Instant::now();
        let raw = fs::read_to_string(receipt_path).map_err(|e| {
            BuildError::Failed(format!(
                "reading boot-capture receipt {}: {e}",
                receipt_path.display()
            ))
        })?;
        let receipt: BootCaptureReceiptV1 = serde_json::from_str(&raw).map_err(|e| {
            BuildError::Failed(format!(
                "parsing boot-capture receipt {}: {e}",
                receipt_path.display()
            ))
        })?;
        validate_boot_capture_receipt(&receipt, &rom).map_err(|e| {
            BuildError::Failed(format!(
                "validating boot-capture receipt {}: {e}",
                receipt_path.display()
            ))
        })?;
        capture_load_secs = load_start.elapsed().as_secs_f64();

        let plan_start = Instant::now();
        let boot_physical = prepared
            .physical
            .iter()
            .find(|candidate| candidate.bank == prepared.resident)
            .ok_or_else(|| {
                BuildError::Failed(format!(
                    "resident bank {} has no proven physical mapping",
                    prepared.resident
                ))
            })?;
        let (candidates, initial_left_out) = capture_candidates(&receipt, boot_physical);
        plan.add_candidates(&rom, &candidates, initial_left_out, capture_rules(args))?;
        capture_plan_secs = plan_start.elapsed().as_secs_f64();
        capture_receipt = Some(receipt);
    }
    let (resolved_backend, c_compiler) = resolve_shard_backend_with(
        requested_backend,
        args.overlays,
        args.driver_cache,
        fn64_runtime::TimingRevision::PLAY == fn64_runtime::TimingRevision::Block,
        c_object::detect_compiler,
    )?;
    let banks = plan.banks();
    let preparation_secs = started.elapsed().as_secs_f64();
    let emit_start = Instant::now();
    let shards = plan.emit_with_backend(resolved_backend)?;
    let units = plan_compile_units_for_field(&shards, plan.first_unproven_bank_index());
    let flags = args.profile.flags();
    let emission_secs = emit_start.elapsed().as_secs_f64();
    if args.prep_timings {
        let mut shard_hasher = Sha256::new();
        for unit in &units {
            let source = super::render_shard_source(unit, &shards);
            update_len_prefixed(&mut shard_hasher, source.as_bytes());
        }
        let shard_sources_sha256 = format!("{:x}", shard_hasher.finalize());
        let prep_report = json!({
            "schema": "fn64.aot-probe.prep-timings.v1",
            "selected_strategy": selected_strategy,
            "units": units.len(),
            "shards": shards.len(),
            "shard_sources_sha256": shard_sources_sha256,
            "rom_read_secs": rom_read_secs,
            "discovery": discovery_timings,
            "prepare": prepare_timings,
            "overlay_plan_secs": overlay_plan_secs,
            "capture_load_secs": capture_load_secs,
            "capture_plan_secs": capture_plan_secs,
            "preparation_secs": preparation_secs,
        });
        eprintln!("{prep_report}");
    }
    stage("compiling");
    let compile_start = Instant::now();
    let miss = || {
        json!({
            "schema": BUILD_SCHEMA, "status": "cache_miss", "refusal": null,
            "fn64_sha": revision, "dirty": dirty, "profile": args.profile.name(),
        })
    };
    let temp = TempDirGuard::create(&parent, FIELD_PROBE_TEMP_PREFIX)?;
    let compiled = if args.cache_only {
        let cache = super::ShardCacheContext::new(super::default_rlib_cache_dir(), &link.runtime)?;
        let mut rlibs = Vec::with_capacity(units.len());
        for unit in &units {
            let key = cache.cache_key(&flags.shard, &super::render_shard_source(unit, &shards));
            let Some(path) = cache.cached_shard(&key) else {
                return Ok(miss());
            };
            rlibs.push(path);
        }
        super::CompiledShards {
            hits: rlibs.len(),
            rlibs,
        }
    } else {
        compile_shards(&units, &shards, &flags, &link.runtime, c_compiler.as_ref())?
    };
    let shard_secs = compile_start.elapsed().as_secs_f64();
    let mut archive_bytes = 0;
    for path in compiled.rlibs.iter().collect::<BTreeSet<_>>() {
        archive_bytes += fs::metadata(path)
            .map_err(|e| format!("measuring shard archive: {e}"))?
            .len();
    }
    let rom_digest: [u8; 32] = Sha256::digest(&rom.bytes).into();
    let mut source = render_field_driver(
        &units, &shards, &banks, &plan, rom_digest, args, revision, dirty,
    );
    let build =
        |source: &str| link_driver(&temp, source, &compiled.rlibs, &flags.driver, &link.driver);
    stage("linking");
    let (binary, driver_secs, cache) = if args.driver_cache {
        writeln!(source, r#"const _: () = assert!(matches!(fn64_k10_probe::CACHE_REVISION, b"{revision}"), "expected clean matching K10 build without PGO");"#).unwrap();
        let inputs = || {
            driver_cache::Inputs::new(
                revision,
                &rom.bytes,
                &source,
                args.profile,
                &link.driver,
                &compiled.rlibs,
            )
        };
        let Some(driver) = driver_cache::reuse(
            &std::env::temp_dir(),
            &root,
            temp.path(),
            args.cache_only,
            inputs,
            || build(&source),
        )?
        else {
            return Ok(miss());
        };
        driver
    } else {
        let link_start = Instant::now();
        let binary = build(&source)?;
        (binary, link_start.elapsed().as_secs_f64(), Value::Null)
    };
    let binary_bytes = fs::metadata(&binary)
        .map_err(|e| format!("measuring field binary: {e}"))?
        .len();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("setting private probe permissions: {e}"))?;
    }
    if let Err(err) = fs::hard_link(&binary, &args.out) {
        #[cfg(windows)]
        if !args.out.exists() {
            fs::rename(&binary, &args.out)
                .map_err(|e| format!("publishing field probe (hard_link: {err}; rename: {e})"))?;
        } else {
            return Err(format!("publishing field probe: {err}").into());
        }
        #[cfg(not(windows))]
        return Err(format!("publishing field probe: {err}").into());
    }
    let built = Built {
        functions,
        rom_digest,
        plan: &plan,
        cold_unsupported: prepared.board.unsupported,
        cold_composed_banks: prepared.composed_bank_count,
        capture_receipt: capture_receipt.as_ref(),
        capture_load_secs,
        capture_plan_secs,
        observed_store: observed_store.as_ref(),
        observed_load_secs,
        observed_plan_secs,
        shards: shards.len(),
        units: units.len(),
        shard_backend: resolved_backend,
        c_shard_flags: c_compiler.as_ref().map(|c| c.flags().to_vec()),
        cache_hits: compiled.hits,
        shard_archive_bytes: archive_bytes,
        executable_bytes: binary_bytes,
        driver_cache: cache,
        preparation_secs,
        emission_secs,
        shard_secs,
        driver_secs,
        build_secs: started.elapsed().as_secs_f64(),
    };
    Ok(built.record(args, revision, dirty))
}

/// What a finished build is and measured.
struct Built<'a> {
    functions: usize,
    rom_digest: [u8; 32],
    plan: &'a OverlayPlan,
    cold_unsupported: u64,
    cold_composed_banks: usize,
    capture_receipt: Option<&'a BootCaptureReceiptV1>,
    capture_load_secs: f64,
    capture_plan_secs: f64,
    observed_store: Option<&'a LoadedObservedStore>,
    observed_load_secs: f64,
    observed_plan_secs: f64,
    shards: usize,
    units: usize,
    shard_backend: ResolvedShardBackend,
    c_shard_flags: Option<Vec<String>>,
    cache_hits: usize,
    shard_archive_bytes: u64,
    executable_bytes: u64,
    driver_cache: Value,
    preparation_secs: f64,
    emission_secs: f64,
    shard_secs: f64,
    driver_secs: f64,
    build_secs: f64,
}

impl Built<'_> {
    fn record(self, args: &Args, revision: &str, dirty: &str) -> Value {
        let flags = args.profile.flags();
        let digest = self.rom_digest.iter().map(|byte| format!("{byte:02x}"));
        let (images, gaps) = (self.plan.image_words(), self.plan.gap_words());
        let resident: usize = self
            .plan
            .resident
            .blocks
            .iter()
            .map(|b| b.words.len())
            .sum();
        let mut record = json!({
            "schema": BUILD_SCHEMA,
            "functions": self.functions,
            "staged_words": resident + images.staged + gaps.staged,
            "native_words": resident + images.native + gaps.native,
            "status": "built",
            "refusal": null,
            "rom_sha256": digest.collect::<String>(),
            "shard_flags": flags.shard,
            "driver_flags": flags.driver,
            "shards": self.shards,
            "units": self.units,
            "cache_hits": self.cache_hits,
            "shard_archive_bytes": self.shard_archive_bytes,
            "executable_bytes": self.executable_bytes,
            "preparation_secs": self.preparation_secs,
            "emission_secs": self.emission_secs,
            "cold": {
                "unsupported": self.cold_unsupported,
                "composed_banks": self.cold_composed_banks,
            },
            "overlays": {
                "compiled": self.plan.images.len(),
                "staged_words": images.staged,
                "native_words": images.native,
                "staged_gap_words": gaps.staged,
                "native_gap_words": gaps.native,
                "called": self.plan.called,
                "lost_words": self.plan.lost,
                "excluded": self.plan.excluded,
            },
            "driver_cache": self.driver_cache,
            "shard_secs": self.shard_secs,
            "driver_secs": self.driver_secs,
            "build_secs": self.build_secs,
            "shard_backend": self.shard_backend.name(),
        });
        if self.shard_backend == ResolvedShardBackend::C {
            let c_flags: Vec<String> = self.c_shard_flags.unwrap_or_else(|| {
                fn64_cpu_runtime_codegen::turns::c::C_FLAGS
                    .iter()
                    .map(|&f| f.to_owned())
                    .collect()
            });
            record["shard_flags"] = json!(c_flags);
            record["fixed_turn_flags"] = record["shard_flags"].clone();
        }
        if let Some(receipt) = self.capture_receipt {
            let cap_words = self
                .plan
                .unproven_image_words_by_origin(CodeOrigin::BootCapture);
            let rules = capture_rules(args);
            let receipt_sha256 = receipt_digest_hex(receipt);
            let banks: Vec<Value> = receipt
                .banks
                .iter()
                .map(|b| {
                    json!({
                        "va_start": format!("{:#010x}", b.va_start),
                        "va_end": format!("{:#010x}", b.va_end),
                        "sha256": b.bytes_sha256,
                    })
                })
                .collect();
            let cap_left_out: Vec<_> = self
                .plan
                .unproven
                .left_out
                .iter()
                .filter(|item| item.origin == CodeOrigin::BootCapture)
                .collect();
            record["capture_report"] = json!({
                "receipt_sha256": receipt_sha256,
                "instruction_budget": receipt.instruction_budget,
                "retired_instructions": receipt.retired_instructions,
                "rsp_launch_policy": receipt.rsp_launch_policy,
                "rsp_modeled_tasks": receipt.rsp_modeled_tasks,
                "word_limit": rules.words,
                "image_limit": rules.images,
                "load_secs": self.capture_load_secs,
                "plan_secs": self.capture_plan_secs,
                "banks": banks,
                "images": self.plan.unproven_image_count_by_origin(CodeOrigin::BootCapture),
                "staged_words": cap_words.staged,
                "native_words": cap_words.native,
                "roots_first_words": self.plan.unproven.roots_first_words,
                "closure_in_refused_pages": self.plan.unproven.closure_in_refused_pages,
                "failed_root_walks": self.plan.unproven.failed_root_walks,
                "left_out": cap_left_out,
                "lost_words": self.plan.unproven.lost,
            });
        }
        if let Some(loaded) = self.observed_store {
            let obs_words = self
                .plan
                .unproven_image_words_by_origin(CodeOrigin::PlayObserved);
            let rules = observed_rules(args, &loaded.plan);
            let obs_left_out: Vec<_> = self
                .plan
                .unproven
                .left_out
                .iter()
                .filter(|item| item.origin == CodeOrigin::PlayObserved)
                .collect();
            record["observed_report"] = json!({
                "plan_sha256": loaded.plan.plan_sha256,
                "word_limit": rules.words,
                "image_limit": rules.images,
                "total_dynamic_instructions": loaded.plan.total_dynamic_instructions,
                "plan_pages": loaded.plan.pages.len(),
                "missing_or_corrupt_blobs": loaded.missing_or_corrupt_blobs,
                "load_secs": self.observed_load_secs,
                "plan_secs": self.observed_plan_secs,
                "images": self.plan.unproven_image_count_by_origin(CodeOrigin::PlayObserved),
                "staged_words": obs_words.staged,
                "native_words": obs_words.native,
                "left_out": obs_left_out,
                "lost_words": self.plan.unproven.lost,
            });
        }
        with_identity(
            record,
            args,
            self.capture_receipt,
            self.observed_store.map(|s| &s.plan),
            revision,
            dirty,
        )
    }
}

fn resident_bank<'a>(
    composed_count: usize,
    resident: &str,
    banks: &'a [MaterializedPackedBank],
    overlays: OverlayPolicy,
) -> Result<&'a MaterializedPackedBank, Refusal> {
    if overlays != OverlayPolicy::Refuse {
        return banks
            .iter()
            .find(|bank| bank.bank == resident)
            .ok_or(Refusal::MissingResidentBank);
    }
    // An unreached overlay is present in composition but absent from the emitted pack.
    match (composed_count, banks) {
        (1, [bank]) if bank.bank == resident => Ok(bank),
        (_, []) | (0, _) => Err(Refusal::MissingResidentBank),
        (_, [bank]) if bank.bank != resident => Err(Refusal::NonresidentBank),
        (_, [_]) => Err(Refusal::UnreachedOverlays {
            composed_banks: composed_count,
        }),
        _ => Err(Refusal::MultipleBanks {
            composed_banks: composed_count,
            emitted_banks: banks.len(),
        }),
    }
}

const MEASURED: &str = r#"
fn measured(entry: ExecutionKey, budget: InstructionBudget, ctx: &mut RecompContext, mem: &mut Rdram) -> BlockRun {
    let run = run_rom_bank_0(entry, budget, ctx, mem);
    CHARGED.fetch_add(u64::from(run.instructions), Ordering::Relaxed);
    run
}
"#;

/// The resident bank holds proven code and gaps. One call runs one shard, which
/// lies in only one of them, so the entry tells which. A bit for each word keeps
/// the test cheap beside builds without it.
const MEASURED_WITH_GAPS: &str = r#"
static GAP_CHARGED: AtomicU64 = AtomicU64::new(0);
static GAP_BITS: std::sync::LazyLock<(u32, Vec<u64>)> = std::sync::LazyLock::new(|| {
    let start = GAPS.first().map_or(0, |gap| gap.start);
    let end = GAPS.last().map_or(0, |gap| gap.end);
    let mut bits = vec![0; ((end - start) as usize / 4).div_ceil(64)];
    for gap in GAPS {
        for word in (gap.start - start) / 4..(gap.end - start) / 4 {
            bits[word as usize / 64] |= 1 << (word % 64);
        }
    }
    (start, bits)
});

fn in_gap(pc: u32) -> bool {
    let (start, bits) = &*GAP_BITS;
    let word = pc.wrapping_sub(*start) / 4;
    bits.get(word as usize / 64).is_some_and(|bits| bits >> (word % 64) & 1 == 1)
}

fn measured(entry: ExecutionKey, budget: InstructionBudget, ctx: &mut RecompContext, mem: &mut Rdram) -> BlockRun {
    let run = run_rom_bank_0(entry, budget, ctx, mem);
    CHARGED.fetch_add(u64::from(run.instructions), Ordering::Relaxed);
    if in_gap(entry.pc.get()) {
        GAP_CHARGED.fetch_add(u64::from(run.instructions), Ordering::Relaxed);
    }
    run
}
"#;

/// How a probe's wrapper calls the runner of bank `index`.
fn bank_call(index: usize, turn_check: bool) -> String {
    if turn_check {
        format!("fn64_k10_probe::turn_check::native(run_rom_bank_{index}, entry, budget, ctx, mem)")
    } else {
        format!("run_rom_bank_{index}(entry, budget, ctx, mem)")
    }
}

fn gap_ranges(plan: &OverlayPlan) -> Vec<std::ops::Range<u32>> {
    let extents = plan
        .gaps
        .iter()
        .map(|gap| overlay_banks::block_extent(&gap.block));
    extents.collect()
}

/// Canonical semantic program identity shared across shard compiler backends
/// (C99 shards vs Rust shards). Because both backends implement bit-exact
/// Block-clock semantics over the same bank/gap/overlay/shard geometry, hashing
/// the canonical program specification instead of backend-specific source text
/// keeps `ProgramArtifactIdentity` identical across macOS (C shards) and
/// Windows (Rust fallback shards) for cross-platform netplay admission.
fn program_artifact_identity(
    preset: &str,
    args: &Args,
    banks: &[MaterializedPackedBank],
    plan: &OverlayPlan,
    shards: &[BankShard],
) -> [u8; 32] {
    let mut identity = Sha256::new();
    update_len_prefixed(&mut identity, b"fn64.program-artifact-identity.v2");
    update_len_prefixed(&mut identity, preset.as_bytes());
    update_len_prefixed(&mut identity, args.overlays.name().as_bytes());
    let host_tag = match args.host {
        Host::Probe => b"probe".as_slice(),
        Host::Shell => b"shell".as_slice(),
    };
    update_len_prefixed(&mut identity, host_tag);
    identity.update([u8::from(args.turn_check)]);
    identity.update((banks.len() as u64).to_le_bytes());
    for bank in banks {
        identity.update(bank.bank_id.to_le_bytes());
        identity.update((bank.blocks.len() as u64).to_le_bytes());
        for block in &bank.blocks {
            identity.update(block.start_va.to_le_bytes());
            identity.update((block.words.len() as u64).to_le_bytes());
            for &word in &block.words {
                identity.update(word.to_le_bytes());
            }
        }
    }
    identity.update((plan.gaps.len() as u64).to_le_bytes());
    for gap in &plan.gaps {
        identity.update(gap.block.start_va.to_le_bytes());
        identity.update((gap.block.words.len() as u64).to_le_bytes());
        for &word in &gap.block.words {
            identity.update(word.to_le_bytes());
        }
        identity.update(gap.next_word().to_le_bytes());
    }
    let origins = plan.image_origins();
    identity.update((origins.len() as u64).to_le_bytes());
    for origin in origins {
        identity.update([origin.index() as u8]);
    }
    identity.update((shards.len() as u64).to_le_bytes());
    for shard in shards {
        identity.update((shard.bank_index as u64).to_le_bytes());
        identity.update((shard.shard_index as u64).to_le_bytes());
        identity.update(shard.start_va.to_le_bytes());
        identity.update(shard.end_va.to_le_bytes());
    }
    identity.update(fn64_runtime::TimingRevision::PLAY.cache_suffix());
    identity.finalize().into()
}

fn render_field_driver(
    units: &[CompileUnit],
    shards: &[BankShard],
    banks: &[MaterializedPackedBank],
    plan: &OverlayPlan,
    rom_digest: [u8; 32],
    args: &Args,
    revision: &str,
    dirty: &str,
) -> String {
    let preset = args.profile.name();
    let mut source = render_bank_dispatchers(super::ExecutionImage::Live, units, shards, banks);
    let overlays = 1..banks.len();
    let native = args.overlays == OverlayPolicy::Native;
    if args.host == Host::Probe {
        source.push_str(
            r#"
use std::sync::atomic::{AtomicU64, Ordering};
static CHARGED: AtomicU64 = AtomicU64::new(0);

"#,
        );
        let measured = if native { MEASURED_WITH_GAPS } else { MEASURED };
        let call = bank_call(0, args.turn_check);
        source.push_str(&measured.replace(&bank_call(0, false), &call));
        let image_origins = plan.image_origins();
        if native {
            let gaps = gap_ranges(plan);
            writeln!(
                source,
                "const GAPS: &[std::ops::Range<u32>] = &{gaps:#010X?};\nstatic OVERLAY_CHARGED: [AtomicU64; {}] = [const {{ AtomicU64::new(0) }}; {}];",
                overlays.len(),
                overlays.len()
            )
            .expect("writing overlay counters");
            source.push_str("static NATIVE_IMAGES: &[fn64_k10_probe::NativeImageCounter] = &[\n");
            for (slot, index) in overlays.clone().enumerate() {
                let origin = image_origins
                    .get(slot)
                    .copied()
                    .unwrap_or(fn64_cpu_runtime::CodeOrigin::ProvenOverlay);
                let bank = &banks[index];
                let start = bank.blocks.first().map_or(0, |b| b.start_va);
                let end = bank
                    .blocks
                    .last()
                    .map_or(0, |b| overlay_banks::block_extent(b).end);
                writeln!(
                    source,
                    "    fn64_k10_probe::NativeImageCounter {{ origin: fn64_cpu_runtime::CodeOrigin::{origin:?}, start: {start:#010X}, end: {end:#010X}, instructions: &OVERLAY_CHARGED[{slot}] }},",
                )
                .expect("writing native image counter");
            }
            source.push_str("];\n");
        }
        for index in overlays.clone() {
            let call = bank_call(index, args.turn_check);
            writeln!(
                source,
                r#"
fn measured_{index}(entry: ExecutionKey, budget: InstructionBudget, ctx: &mut RecompContext, mem: &mut Rdram) -> BlockRun {{
    let run = {call};
    CHARGED.fetch_add(u64::from(run.instructions), Ordering::Relaxed);
    OVERLAY_CHARGED[{}].fetch_add(u64::from(run.instructions), Ordering::Relaxed);
    run
}}"#,
                index - overlays.start
            )
            .expect("writing overlay runner");
        }
    }
    let artifact = program_artifact_identity(&preset, args, banks, plan, shards);
    // Desktop native games use the Windows GUI subsystem so launching them does
    // not flash a console window; inserted after hashing so ProgramArtifactIdentity
    // remains identical across platforms and independent of host metadata.
    if args.host == Host::Shell {
        source.insert_str(0, "#![cfg_attr(windows, windows_subsystem = \"windows\")]\n");
    }
    let (resident_runner, overlay_runner, report) = match args.host {
        Host::Probe => (
            "measured",
            "measured_",
            r#"let images: Vec<u64> = OVERLAY_CHARGED.iter().map(|image| image.load(Ordering::Relaxed)).collect();
    println!("[aot-overlays] gap_instructions={} overlay_instructions={} images={images:?}", GAP_CHARGED.load(Ordering::Relaxed), images.iter().sum::<u64>());"#,
        ),
        Host::Shell => ("run_rom_bank_0", "run_rom_bank_", ""),
    };
    let (stage, report) = if !native {
        (String::new(), String::new())
    } else {
        render_overlay_stage(
            &mut source,
            overlays,
            plan,
            resident_runner,
            overlay_runner,
            artifact,
        );
        ("stage_overlays();".to_owned(), report.to_owned())
    };
    let clock = fn64_runtime::TimingRevision::PLAY;
    let tables = if args.turn_check {
        render_bank_tables(banks, &plan.bank_extents())
    } else {
        String::new()
    };
    let staged_words_by_origin = plan.staged_words_by_origin();
    let gap_charged_expr = if native { "Some(&GAP_CHARGED)" } else { "None" };
    let native_images_expr = if native { "NATIVE_IMAGES" } else { "&[]" };
    match args.host {
        Host::Probe => writeln!(
            source,
            r#"
fn main() {{
    {tables}{stage}
    fn64_k10_probe::run_generated(fn64_k10_probe::GeneratedProbe {{
        program: fn64_k10_probe::GeneratedProgram {{
            timing_revision: fn64_k10_probe::TimingRevision::{clock:?},
            rom_digest: {rom_digest:?},
            code: code_bank_0(),
            runner: measured,
            artifact: fn64_cpu_runtime::ProgramArtifactIdentity::new({artifact:?}),
        }},
        profile: {preset:?},
        fn64_sha: {revision:?},
        dirty: {dirty:?},
        charged: &CHARGED,
        gap_charged: {gap_charged_expr},
        staged_words_by_origin: {staged_words_by_origin:?},
        native_images: {native_images_expr},
    }});
    {report}
}}"#
        ),
        Host::Shell => {
            let code = match args.overlays {
                OverlayPolicy::Refuse | OverlayPolicy::Dynamic => "Resident",
                OverlayPolicy::Native => "ResidentAndOverlays",
            };
            writeln!(
                source,
                r#"
const _: () = assert!(matches!(fn64_shell_play::ENGINE_REVISION, b"{revision}"), "generator and shell revisions differ");

fn program() -> fn64_shell_play::GeneratedProgram {{
    {stage}
    fn64_shell_play::GeneratedProgram {{
        timing_revision: fn64_shell_play::TimingRevision::{clock:?},
        rom_digest: {rom_digest:?},
        code: code_bank_0(),
        runner: run_rom_bank_0,
        artifact: fn64_cpu_runtime::ProgramArtifactIdentity::new({artifact:?}),
    }}
}}

fn main() {{
    fn64_shell_play::run_native({rom_digest:?}, fn64_shell_play::NativeCode::{code}, program);
}}"#
            )
        }
    }
    .expect("writing field probe entry");
    source
}

/// Hand the words and fixed turns of every bank to the turn check (#1122).
fn render_bank_tables(
    banks: &[MaterializedPackedBank],
    proven: &[std::ops::Range<u32>],
) -> String {
    let tables = banks.iter().zip(proven).enumerate().map(|(index, (bank, proven))| {
        let id = bank.bank_id;
        format!(
            "fn64_k10_probe::turn_check::BankTable {{ id: {id:#018X}, words: WORDS_{index}, spans: SPANS_{index}, shards: SHARDS_{index}.iter().map(|shard| (shard.0, shard.1)).collect(), proven: {proven:#010X?}, fixed: vec![0..u32::MAX] }}"
        )
    });
    let tables: Vec<_> = tables.collect();
    format!(
        "fn64_k10_probe::turn_check::describe(vec![{}]);\n    ",
        tables.join(", ")
    )
}

/// Hand the overlay banks to the ABI on the thread that is about to boot.
fn render_overlay_stage(
    source: &mut String,
    overlays: std::ops::Range<usize>,
    plan: &OverlayPlan,
    resident_runner: &str,
    overlay_runner: &str,
    artifact: [u8; 32],
) {
    let image_origins = plan.image_origins();
    let bank = |index: usize, runner: String, origin: fn64_cpu_runtime::CodeOrigin| {
        format!(
            "fn64_abi::recompiled::GeneratedBankV1 {{ code: code_bank_{index}(), runner: {runner}, artifact: ARTIFACT, origin: fn64_cpu_runtime::CodeOrigin::{origin:?} }}"
        )
    };
    writeln!(
        source,
        "\nfn stage_overlays() {{\n    const ARTIFACT: fn64_cpu_runtime::ProgramArtifactIdentity = fn64_cpu_runtime::ProgramArtifactIdentity::new({artifact:?});\n    fn64_abi::recompiled::stage_generated_overlays_v1(fn64_abi::recompiled::GeneratedOverlaysV1 {{\n        resident: {},\n        images: vec![",
        bank(
            0,
            resident_runner.to_owned(),
            fn64_cpu_runtime::CodeOrigin::ProvenResident
        )
    )
    .expect("writing overlay stage");
    for (slot, index) in overlays.enumerate() {
        let origin = image_origins
            .get(slot)
            .copied()
            .unwrap_or(fn64_cpu_runtime::CodeOrigin::ProvenOverlay);
        writeln!(
            source,
            "            {},",
            bank(index, format!("{overlay_runner}{index}"), origin)
        )
        .expect("writing overlay stage");
    }
    source.push_str("        ],\n");
    source.push_str("        resident_gaps: vec![");
    for range in gap_ranges(plan) {
        write!(source, "{:#010X}..{:#010X}, ", range.start, range.end)
            .expect("writing overlay stage");
    }
    source.push_str("],\n");
    source.push_str("    });\n}\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_drivers_stamp_the_literal_clock_selected_at_generation() {
        use clap::Parser;
        let bank = super::super::tests::bank(0x8000_0400, 16);
        let plan = OverlayPlan::resident_only(&bank);
        let mut args = Args::parse_from([
            "build-aot-probe",
            "--rom=input",
            "--probe-artifacts=records",
            "--out=output",
        ]);
        for (host, library) in [
            (Host::Probe, "fn64_k10_probe"),
            (Host::Shell, "fn64_shell_play"),
        ] {
            args.host = host;
            let driver = render_field_driver(
                &[],
                &[],
                &plan.banks(),
                &plan,
                [7; 32],
                &args,
                "0123abcd",
                "false",
            );
            let clock = fn64_runtime::TimingRevision::PLAY;
            let stamp = format!("timing_revision: {library}::TimingRevision::{clock:?},");
            assert!(driver.lines().any(|line| line.trim() == stamp), "{host:?}");
            let has_win_subsystem =
                driver.starts_with("#![cfg_attr(windows, windows_subsystem = \"windows\")]\n");
            assert_eq!(has_win_subsystem, host == Host::Shell, "{host:?}");
        }
    }

    #[test]
    fn strip_verbatim_prefix_handles_drive_unc_and_regular_paths() {
        assert_eq!(
            strip_verbatim_prefix_str(r"\\?\C:\Users\dev\aot-cache\staging").as_deref(),
            Some(r"C:\Users\dev\aot-cache\staging")
        );
        assert_eq!(
            strip_verbatim_prefix_str(r"\\?\UNC\server\share\fn64").as_deref(),
            Some(r"\\server\share\fn64")
        );
        assert_eq!(strip_verbatim_prefix_str(r"C:\Users\dev\fn64"), None);
        assert_eq!(strip_verbatim_prefix_str("/tmp/fn64"), None);
    }

    #[test]
    fn native_identity_is_independent_of_build_host() {
        use clap::Parser;
        use std::{env, process::Command};

        // Change the build environment in isolated processes. Other tests
        // can be generating code on this thread pool at the same time.
        if let Some(jobs) = env::var_os("GATE_IDENTITY_TEST_WORKERS") {
            let root = env::current_dir().unwrap();
            assert_eq!(
                super::super::shard_compile_jobs().unwrap().to_string(),
                jobs.to_str().unwrap()
            );
            let args = Args::parse_from([
                "build-aot-probe".into(),
                "--host=shell".into(),
                "--profile=play-native".into(),
                "--overlays=dynamic".into(),
                "--rom".into(),
                root.join("input").into_os_string(),
                "--probe-artifacts".into(),
                root.join("records").into_os_string(),
                "--out".into(),
                root.join("driver").into_os_string(),
            ]);
            let generate = |word| {
                let mut bank = super::super::tests::bank(0x8000_0400, 16);
                bank.blocks[0].words[0] = word;
                let plan = OverlayPlan::resident_only(&bank);
                let shards = plan.emit().unwrap();
                let driver = render_field_driver(
                    &super::super::plan_compile_units(&shards),
                    &shards,
                    &plan.banks(),
                    &plan,
                    [1; 32],
                    &args,
                    "fixture",
                    "false",
                );
                driver
                    .split_once("ProgramArtifactIdentity::new(")
                    .unwrap()
                    .1
                    .split_once(')')
                    .unwrap()
                    .0
                    .to_owned()
            };
            let id = generate(0x2408_0001);
            assert_ne!(id, generate(0x2408_0002));
            println!("\nartifact={id}");
            return;
        }

        let build = |user: &str, jobs: &str| {
            let temp = TempDirGuard::create(&env::temp_dir(), "fn64-identity").unwrap();
            let root = temp.path().join(user);
            fs::create_dir(&root).unwrap();
            let output = Command::new(env::current_exe().unwrap())
                .args(["native_identity_is_independent_of_build_host", "--nocapture"])
                .env("GATE_IDENTITY_TEST_WORKERS", jobs)
                .env("FN64_RECOMPILE_JOBS", jobs)
                .env("USER", user)
                .env("USERNAME", user)
                .env("HOME", &root)
                .env("CARGO_TARGET_DIR", root.join("target"))
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .find_map(|line| line.strip_prefix("artifact="))
                .unwrap()
                .to_owned()
        };
        assert_eq!(build("one", "1"), build("two", "8"));
    }

    /// A bank called any other way would be missing from the check of native
    /// turns (#1122), and the taps must not reach any other build.
    #[test]
    fn only_a_turn_check_driver_calls_its_banks_through_the_tap() {
        use clap::Parser;
        let plan = overlay_banks::tests::plan_with_two_images();
        let (shards, banks) = (plan.emit().unwrap(), plan.banks());
        assert_eq!(banks.len(), 3);
        let driver = |extra: &[&str]| {
            let args = [
                "build-aot-probe",
                "--rom=input",
                "--probe-artifacts=records",
                "--out=output",
                "--overlays=native",
            ];
            let args = Args::parse_from(args.iter().chain(extra));
            let units = super::super::plan_compile_units(&shards);
            render_field_driver(
                &units, &shards, &banks, &plan, [1; 32], &args, "fixture", "false",
            )
        };
        let (plain, shell) = (driver(&[]), driver(&["--host=shell"]));
        let checked = driver(&["--turn-check"]);
        assert!(!plain.contains("turn_check") && !shell.contains("turn_check"));
        for index in 0..banks.len() {
            let (direct, tapped) = (bank_call(index, false), bank_call(index, true));
            assert_eq!(plain.matches(&direct).count(), 1);
            assert_eq!(checked.matches(&direct).count(), 0);
            assert_eq!(checked.matches(&tapped).count(), 1);
            let proven = format!("proven: {:#010X?}", plan.bank_extents()[index]);
            assert!(checked.contains(&proven), "{proven}");
        }
        assert_eq!(checked.matches("turn_check::describe(").count(), 1);
        assert_eq!(checked.matches("turn_check::BankTable {").count(), banks.len());
    }

    #[test]
    fn a_built_record_names_the_overlay_policy_beside_the_overlay_counts() {
        use clap::Parser;
        for policy in ["refuse", "dynamic", "native"] {
            let args = Args::parse_from([
                "build-aot-probe",
                "--rom=input",
                "--probe-artifacts=records",
                "--out=output",
                "--profile=play-native",
                "--overlays",
                policy,
            ]);
            let record = json!({"overlays": {"compiled": 3}});
            assert_eq!(
                with_identity(record, &args, None, None, "0123abcd", "false"),
                json!({
                    "overlays": {"compiled": 3},
                    "timing_revision": fn64_runtime::TimingRevision::PLAY.name(),
                    "overlay_policy": policy,
                    "profile": "play-native",
                    "fn64_sha": "0123abcd",
                    "dirty": "false",
                    "capture": "none",
                })
            );
        }
    }

    fn built(plan: &OverlayPlan, rom_digest: [u8; 32]) -> Built<'_> {
        Built {
            functions: 2,
            rom_digest,
            plan,
            cold_unsupported: 0,
            cold_composed_banks: 0,
            capture_receipt: None,
            capture_load_secs: 0.0,
            capture_plan_secs: 0.0,
            observed_store: None,
            observed_load_secs: 0.0,
            observed_plan_secs: 0.0,
            shards: 3,
            units: 2,
            shard_backend: ResolvedShardBackend::Rust,
            c_shard_flags: None,
            cache_hits: 1,
            shard_archive_bytes: 4096,
            executable_bytes: 8192,
            driver_cache: Value::Null,
            preparation_secs: 0.25,
            emission_secs: 0.5,
            shard_secs: 1.25,
            driver_secs: 2.5,
            build_secs: 4.5,
        }
    }

    #[test]
    fn a_build_that_reached_the_word_limit_says_so_in_its_record() {
        use clap::Parser;
        let args = Args::parse_from([
            "build-aot-probe",
            "--rom=input",
            "--probe-artifacts=records",
            "--out=output",
            "--overlays=native",
        ]);
        let plan = overlay_banks::tests::plan_at_the_word_limit();
        let written = built(&plan, [0; 32])
            .record(&args, "0123abcd", "false")
            .to_string();
        let read: Value = serde_json::from_str(&written).unwrap();
        assert_eq!(read["functions"], 2);
        assert!(read["native_words"].as_u64().unwrap() > 0);
        assert!(read["native_words"].as_u64().unwrap() <= read["staged_words"].as_u64().unwrap());
        assert_eq!(
            read["overlays"]["called"],
            json!({"functions": 2, "words": 6, "refused": 0, "over_limit": 1})
        );
    }

    /// Online play refuses a player whose build compiled something else, so
    /// what a driver says it compiled is what it has to hand over. That the
    /// runtime then adopts it is up to fn64-abi's
    /// `a_shell_drivers_overlays_are_adopted`, which runs the sample.
    #[test]
    fn a_shell_driver_says_what_was_compiled() {
        use clap::Parser;
        let [resident, overlay] =
            [("boot", 1, 0x8000_0400), ("overlay", 2, 0x8010_0000)].map(|(name, id, start_va)| {
                MaterializedPackedBank {
                    bank: name.into(),
                    bank_id: id,
                    blocks: vec![fn64_discover::block_pack::MaterializedPackedBlock {
                        start_va,
                        words: vec![0x03e0_0008, 0],
                    }],
                }
            });
        let plan = OverlayPlan::resident_only(&resident);
        let banks = [resident, overlay];
        for (policy, code) in [
            ("refuse", "Resident"),
            ("dynamic", "Resident"),
            ("native", "ResidentAndOverlays"),
        ] {
            let args = Args::parse_from([
                "build-aot-probe",
                "--rom=input",
                "--probe-artifacts=records",
                "--out=output",
                "--host=shell",
                "--overlays",
                policy,
            ]);
            let overlays = policy == "native";
            let banks = &banks[..1 + usize::from(overlays)];
            let driver =
                render_field_driver(&[], &[], banks, &plan, [7; 32], &args, "0123abcd", "false");
            if overlays {
                // A driver that differs here needs a new sample, which that
                // test then has to accept.
                const SAMPLE: &str = include_str!("../../../../../docs/samples/aot-shell-driver.rs");
                // `include!` takes no inner attributes.
                let (subsystem, rest) = driver.split_once('\n').expect("a driver has lines");
                assert_eq!(
                    subsystem,
                    "#![cfg_attr(windows, windows_subsystem = \"windows\")]"
                );
                let (attributes, rest) = rest.split_once('\n').expect("a driver has lines");
                assert_eq!(attributes, "#![allow(clippy::all, unused)]");
                assert_eq!(rest, SAMPLE);
            }
            let call = format!(", fn64_shell_play::NativeCode::{code}, program);");
            assert!(driver.contains(&call), "{policy}: {driver}");

            let body = |function: &str| {
                let (_, rest) = driver.split_once(&format!("\nfn {function}("))?;
                Some(rest.split_once("\n}").expect("a function ends").0)
            };
            let program = body("program").expect("a shell driver has a program");
            assert_eq!(
                program.contains("\n    stage_overlays();"),
                overlays,
                "{policy}: {driver}"
            );
            let image = "GeneratedBankV1 { code: code_bank_1(), runner: run_rom_bank_1,";
            assert_eq!(
                body("stage_overlays").is_some_and(|stage| stage.contains(image)),
                overlays,
                "{policy}: {driver}"
            );
        }
    }

    /// fn64-shell's `the_builders_own_report_is_understood` reads the same
    /// file, so a change here that the app cannot read fails there.
    #[test]
    fn the_report_matches_the_sample_that_the_shell_reads() {
        use clap::Parser;
        const SAMPLE: &str = include_str!("../../../../../docs/samples/aot-build-report.jsonl");
        const REVISION: &str = "0123abcd";
        let args = Args::parse_from([
            "build-aot-probe",
            "--rom=input",
            "--probe-artifacts=records",
            "--out=output",
            "--host=shell",
            "--progress",
            "--profile=play-native",
            "--overlays=native",
        ]);
        // The synthetic image that the shell's tests build.
        let mut image = vec![1; 0x2000];
        image[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        let plan = OverlayPlan::resident_only(&MaterializedPackedBank {
            bank: "boot".into(),
            bank_id: 1,
            blocks: Vec::new(),
        });
        let built = built(&plan, Sha256::digest(image).into());
        let failed = |error: BuildError| {
            let (mut record, _) = failure_record(args.profile, error);
            // A stamped test binary names its own.
            for (name, value) in [("fn64_sha", REVISION), ("dirty", "false")] {
                assert!(record[name].is_string(), "{name} in {record}");
                record[name] = value.into();
            }
            record
        };
        let lines = [
            stage_record("discovering"),
            stage_record("compiling"),
            stage_record("linking"),
            built.record(&args, REVISION, "false"),
            failed(Refusal::DiscoveryRejected.into()),
            failed(COMPILER_KILLED.to_owned().into()),
            failed("private diagnostics".to_owned().into()),
        ];
        let text = lines.each_ref().map(Value::to_string).join("\n");
        let sample: Vec<Value> = SAMPLE
            .lines()
            .map(|line| {
                let mut line: Value = serde_json::from_str(line).unwrap();
                // The sample names the block clock.
                if let Some(clock) = line.get_mut("timing_revision") {
                    assert_eq!(*clock, "block");
                    *clock = fn64_runtime::TimingRevision::PLAY.name().into();
                }
                line
            })
            .collect();
        assert_eq!(lines[..], sample, "the sample would have to be:\n{text}\n");
    }

    #[test]
    fn probe_cli_defaults_to_gate_and_accepts_one_typed_preset() {
        use clap::{Parser, ValueEnum};
        let args = [
            "build-aot-probe",
            "--rom",
            "input",
            "--probe-artifacts",
            "records",
            "--out",
            "output",
        ];
        assert_eq!(
            Args::try_parse_from(args).unwrap().profile,
            BuildProfile::Gate
        );
        assert_eq!(Args::try_parse_from(args).unwrap().shard_backend, None);
        assert_eq!(
            crate::commands::build_aot_probe::resolve_requested_shard_backend(None, None).unwrap(),
            ShardBackend::Auto,
        );
        assert_eq!(
            Args::try_parse_from(args.into_iter().chain(["--shard-backend", "auto"]))
                .unwrap()
                .shard_backend,
            Some(ShardBackend::Auto),
        );
        assert_eq!(
            Args::try_parse_from(args.into_iter().chain(["--shard-backend", "c"]))
                .unwrap()
                .shard_backend,
            Some(ShardBackend::C),
        );
        assert_eq!(
            Args::try_parse_from(args.into_iter().chain(["--shard-backend", "rust"]))
                .unwrap()
                .shard_backend,
            Some(ShardBackend::Rust),
        );
        assert_eq!(
            crate::commands::build_aot_probe::resolve_requested_shard_backend(
                None,
                Some(std::ffi::OsStr::new("rust"))
            )
            .unwrap(),
            ShardBackend::Rust,
        );
        assert_eq!(
            crate::commands::build_aot_probe::resolve_requested_shard_backend(
                Some(ShardBackend::C),
                Some(std::ffi::OsStr::new("rust"))
            )
            .unwrap(),
            ShardBackend::C,
        );
        assert!(
            crate::commands::build_aot_probe::resolve_requested_shard_backend(
                None,
                Some(std::ffi::OsStr::new("invalid"))
            )
            .is_err()
        );
        assert!(!Args::try_parse_from(args).unwrap().prep_timings);
        assert!(
            Args::try_parse_from(args.into_iter().chain(["--prep-timings"]))
                .unwrap()
                .prep_timings
        );
        for &profile in BuildProfile::value_variants() {
            let name = profile.name();
            let parsed =
                Args::try_parse_from(args.into_iter().chain(["--profile", name.as_str()])).unwrap();
            assert_eq!(parsed.profile, profile);
        }
        assert!(Args::try_parse_from(args.into_iter().chain(["--profile", "play-o0"])).is_err());
    }

    #[test]
    fn resident_only_probe_refuses_unreached_and_emitted_overlays() {
        let boot = MaterializedPackedBank {
            bank: "boot".into(),
            bank_id: 1,
            blocks: Vec::new(),
        };
        let overlay = MaterializedPackedBank {
            bank: "overlay".into(),
            bank_id: 2,
            blocks: Vec::new(),
        };
        let one = std::slice::from_ref(&boot);
        assert!(resident_bank(1, "boot", one, OverlayPolicy::Refuse).is_ok());
        let both = [overlay.clone(), boot.clone()];
        assert_eq!(
            resident_bank(2, "boot", &both, OverlayPolicy::Dynamic)
                .unwrap()
                .bank,
            "boot"
        );
        assert_eq!(
            resident_bank(1, "boot", &both[..1], OverlayPolicy::Dynamic).unwrap_err(),
            Refusal::MissingResidentBank
        );
        assert_eq!(
            resident_bank(2, "boot", one, OverlayPolicy::Refuse).unwrap_err(),
            Refusal::UnreachedOverlays { composed_banks: 2 }
        );
        assert_eq!(
            resident_bank(1, "boot", &[], OverlayPolicy::Refuse).unwrap_err(),
            Refusal::MissingResidentBank
        );
        assert_eq!(
            resident_bank(
                1,
                "boot",
                std::slice::from_ref(&overlay),
                OverlayPolicy::Refuse
            )
            .unwrap_err(),
            Refusal::NonresidentBank
        );
        assert_eq!(
            resident_bank(2, "boot", &[boot, overlay], OverlayPolicy::Refuse).unwrap_err(),
            Refusal::MultipleBanks {
                composed_banks: 2,
                emitted_banks: 2
            }
        );
    }

    #[test]
    fn census_distinguishes_refusals_from_tool_errors_without_private_details() {
        for (reason, expected) in [
            (
                Refusal::BootCaptureNotSupported,
                "boot_capture_not_supported",
            ),
            (Refusal::RomTooLarge { bytes: 2, limit: 1 }, "rom_too_large"),
            (Refusal::DiscoveryRejected, "discovery_rejected"),
            (Refusal::PreparationRejected, "preparation_rejected"),
            (
                Refusal::UnsupportedDestinations { count: 3 },
                "unsupported_destinations",
            ),
            (
                Refusal::UnreachedOverlays { composed_banks: 2 },
                "unreached_overlays",
            ),
            (
                Refusal::MultipleBanks {
                    composed_banks: 2,
                    emitted_banks: 2,
                },
                "multiple_banks",
            ),
            (Refusal::MissingResidentBank, "missing_resident_bank"),
            (Refusal::NonresidentBank, "nonresident_bank"),
        ] {
            let error = BuildError::Refused(reason, "private diagnostics".into());
            let (record, detail) = failure_record(BuildProfile::PlayO2, error);
            assert_eq!(record["status"], "refused");
            assert_eq!(record["profile"], "play-o2");
            assert_eq!(record["refusal"]["reason"], expected);
            assert!(!record.to_string().contains(detail.as_str()));
        }
        let (record, detail) = failure_record(
            BuildProfile::Gate,
            BuildError::Failed("private diagnostics".into()),
        );
        assert_eq!(record["status"], "error");
        assert!(record["refusal"].is_null());
        assert!(!record.to_string().contains(detail.as_str()));
    }

    #[test]
    #[cfg(unix)]
    fn a_killed_compiler_is_not_reported_as_an_error_of_the_rom() {
        let status = |script| {
            let mut shell = std::process::Command::new("/bin/sh");
            shell.args(["-c", script]).status().unwrap()
        };
        assert!(super::super::refuse_killed_compiler(status("exit 1")).is_ok());
        let killed = super::super::refuse_killed_compiler(status("kill -9 $$")).unwrap_err();
        let (record, _) = failure_record(BuildProfile::PlayNative, killed.into());
        assert_eq!(record["status"], "interrupted");
    }

    #[test]
    fn a_probe_record_lists_native_work_by_origin() {
        use clap::Parser;
        let resident = MaterializedPackedBank {
            bank: "boot".into(),
            bank_id: 1,
            blocks: vec![fn64_discover::block_pack::MaterializedPackedBlock {
                start_va: 0x8000_0400,
                words: vec![0x03e0_0008, 0],
            }],
        };
        let overlay = MaterializedPackedBank {
            bank: "overlay".into(),
            bank_id: 2,
            blocks: vec![fn64_discover::block_pack::MaterializedPackedBlock {
                start_va: 0x8010_0000,
                words: vec![0x03e0_0008, 0, 0, 0],
            }],
        };
        let mut plan = OverlayPlan::resident_only(&resident);
        plan.images.push(overlay_banks::OverlayImage {
            bank: overlay.clone(),
            origin: fn64_cpu_runtime::CodeOrigin::BootCapture,
        });
        let args = Args::parse_from([
            "build-aot-probe",
            "--rom=input",
            "--probe-artifacts=records",
            "--out=output",
            "--host=probe",
            "--overlays=native",
        ]);
        let driver = render_field_driver(
            &[],
            &[],
            &plan.banks(),
            &plan,
            [7; 32],
            &args,
            "0123abcd",
            "false",
        );
        assert!(driver.contains("origin: fn64_cpu_runtime::CodeOrigin::BootCapture, start: 0x80100000, end: 0x80100010, instructions: &OVERLAY_CHARGED[0]"));
        assert!(driver.contains("gap_charged: Some(&GAP_CHARGED),"));
        assert!(driver.contains("staged_words_by_origin: [2, 0, 0, 4, 0],"));
        assert!(driver.contains("native_images: NATIVE_IMAGES,"));
    }

    #[test]
    fn boot_capture_needs_native_overlays() {
        let base = |policy: &str| {
            vec![
                "--rom=input",
                "--probe-artifacts=records",
                "--out=output",
                "--overlays",
                policy,
                "--boot-capture=receipt.json",
            ]
            .into_iter()
            .map(std::ffi::OsString::from)
            .collect::<Vec<_>>()
        };
        for policy in ["refuse", "dynamic"] {
            let err = crate::commands::build_aot_probe::run(base(policy)).unwrap_err();
            let message = format!("{err:?}");
            assert!(
                message.contains("--boot-capture needs --overlays native"),
                "{policy}: {message}"
            );
        }
    }

    #[test]
    fn the_environment_receipt_is_still_refused() {
        use clap::Parser;
        use std::{env, process::Command};

        if env::var_os("GATE_ENV_RECEIPT_REFUSAL_CHILD").is_some() {
            let args = Args::parse_from([
                "build-aot-probe",
                "--rom=input",
                "--probe-artifacts=records",
                "--out=output",
                "--overlays=native",
            ]);
            match build_impl(&args, ShardBackend::Auto) {
                Err(BuildError::Refused(Refusal::BootCaptureNotSupported, msg)) => {
                    assert!(msg.contains("FN64_BOOT_CAPTURE_RECEIPT"), "{msg}");
                    return;
                }
                other => panic!("expected BootCaptureNotSupported refusal, got {:?}", other.is_ok()),
            }
        }

        let output = Command::new(env::current_exe().unwrap())
            .args([
                "commands::gate_rom_recompile::field_probe::tests::the_environment_receipt_is_still_refused",
                "--exact",
                "--nocapture",
            ])
            .env("GATE_ENV_RECEIPT_REFUSAL_CHILD", "1")
            .env("FN64_BOOT_CAPTURE_RECEIPT", "/nonexistent/receipt.json")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"), "{output:?}");
    }

    #[test]
    fn capture_identity_distinguishes_word_limit_image_limit_and_receipt_contents() {
        use clap::Parser;
        use fn64_discover::boot_capture::{
            BootCaptureBankV1, BootInputScheduleV1, RspLaunchPolicyV1,
            BOOT_CAPTURE_RECEIPT_SCHEMA_V1,
        };
        let make_receipt = |bytes_sha: &str, roots: Vec<u32>| BootCaptureReceiptV1 {
            schema: BOOT_CAPTURE_RECEIPT_SCHEMA_V1.to_owned(),
            normalized_rom_sha256: "a".repeat(64),
            instruction_budget: 20_000_000,
            retired_instructions: 1234,
            rsp_launch_policy: RspLaunchPolicyV1::StopAtFirstLaunch,
            rsp_modeled_tasks: 0,
            input_schedule: BootInputScheduleV1::Neutral,
            vi_cadence: Default::default(),
            superseded_banks: 0,
            deterministic_runs: 2,
            banks: vec![BootCaptureBankV1 {
                bank: "boot_capture_80100000".to_owned(),
                va_start: 0x8010_0000,
                va_end: 0x8010_0008,
                physical_start: 0x0010_0000,
                bytes_sha256: bytes_sha.to_owned(),
                bytes: vec![0; 8],
                seed_roots: roots,
                generation: 0,
            }],
        };
        let args_with = |extra: &[&str]| {
            let base = [
                "build-aot-probe",
                "--rom=input",
                "--probe-artifacts=records",
                "--out=output",
                "--overlays=native",
                "--boot-capture=receipt.json",
            ];
            Args::parse_from(base.into_iter().chain(extra.iter().copied()))
        };
        let r_a = make_receipt(&"1".repeat(64), vec![0x8010_0000]);
        let r_b = make_receipt(&"2".repeat(64), vec![0x8010_0000]);
        let r_c = make_receipt(&"1".repeat(64), vec![0x8010_0004]);

        let id_default = capture_identity(&args_with(&[]), Some(&r_a));
        let id_words = capture_identity(&args_with(&["--capture-words=8192"]), Some(&r_a));
        let id_images = capture_identity(&args_with(&["--capture-images=1"]), Some(&r_a));
        let id_other_bytes = capture_identity(&args_with(&[]), Some(&r_b));
        let id_other_roots = capture_identity(&args_with(&[]), Some(&r_c));

        assert_ne!(id_default, id_words, "changing --capture-words must change identity");
        assert_ne!(id_default, id_images, "changing --capture-images must change identity");
        assert_ne!(id_default, id_other_bytes, "changing receipt bytes must change identity");
        assert_ne!(id_default, id_other_roots, "changing receipt roots must change identity");
        assert!(id_default.starts_with("receipt:32768:64:"));
        assert!(id_images.starts_with("receipt:32768:1:"));
    }

    #[test]
    fn a_capture_build_names_its_capture_and_keeps_the_cold_counts() {
        use clap::Parser;
        use fn64_discover::boot_capture::{
            BootCaptureViCadenceV2, BootInputScheduleV1, RspLaunchPolicyV1,
            BOOT_CAPTURE_RECEIPT_SCHEMA_V1,
        };
        let resident = MaterializedPackedBank {
            bank: "boot".into(),
            bank_id: 1,
            blocks: Vec::new(),
        };
        let plan = OverlayPlan::resident_only(&resident);
        let receipt = BootCaptureReceiptV1 {
            schema: BOOT_CAPTURE_RECEIPT_SCHEMA_V1.to_owned(),
            normalized_rom_sha256: "a".repeat(64),
            instruction_budget: 20_000_000,
            retired_instructions: 1234,
            rsp_launch_policy: RspLaunchPolicyV1::StopAtFirstLaunch,
            rsp_modeled_tasks: 0,
            input_schedule: BootInputScheduleV1::Neutral,
            vi_cadence: Default::default(),
            superseded_banks: 0,
            deterministic_runs: 2,
            banks: Vec::new(),
        };
        let args = Args::parse_from([
            "build-aot-probe",
            "--rom=input",
            "--probe-artifacts=records",
            "--out=output",
            "--overlays=native",
            "--boot-capture=receipt.json",
            "--capture-words=16384",
            "--capture-images=8",
        ]);
        let mut b = built(&plan, [3; 32]);
        b.cold_unsupported = 7;
        b.cold_composed_banks = 2;
        b.capture_receipt = Some(&receipt);
        let record = b.record(&args, "0123abcd", "false");
        let expected_digest = receipt_digest_hex(&receipt);
        assert_eq!(
            record["capture"],
            format!("receipt:16384:8:{expected_digest}")
        );
        // Schedule and cadence each name a different capture.
        let identities: std::collections::BTreeSet<String> = [
            (BootInputScheduleV1::Neutral, Default::default()),
            (BootInputScheduleV1::TitleAdvanceV1, Default::default()),
            (BootInputScheduleV1::Neutral, BootCaptureViCadenceV2::Realistic250k),
            (BootInputScheduleV1::TitleAdvanceV1, BootCaptureViCadenceV2::Realistic250k),
            (BootInputScheduleV1::MenuConfirmV1, BootCaptureViCadenceV2::Realistic250k),
            (BootInputScheduleV1::MenuNavigateV1, BootCaptureViCadenceV2::Realistic250k),
        ]
        .into_iter()
        .map(|(input_schedule, vi_cadence)| {
            receipt_digest_hex(&BootCaptureReceiptV1 {
                input_schedule,
                vi_cadence,
                ..receipt.clone()
            })
        })
        .collect();
        assert_eq!(identities.len(), 6);
        let mut identities = identities;
        for policy in [
            RspLaunchPolicyV1::CompleteModeledTasks,
            RspLaunchPolicyV1::AsyncGraphicsV1,
        ] {
            for schedule in [
                BootInputScheduleV1::TitleAdvanceV1,
                BootInputScheduleV1::AnalogMenuV1,
            ] {
                assert!(identities.insert(receipt_digest_hex(&BootCaptureReceiptV1 {
                    rsp_launch_policy: policy,
                    input_schedule: schedule,
                    ..receipt.clone()
                })));
            }
        }
        assert!(identities.contains(&expected_digest));
        assert_eq!(record["cold"], json!({"unsupported": 7, "composed_banks": 2}));
        assert_eq!(record["capture_report"]["receipt_sha256"], expected_digest);
        assert_eq!(record["capture_report"]["retired_instructions"], 1234);
        assert_eq!(record["capture_report"]["word_limit"], 16384);
        assert_eq!(record["capture_report"]["image_limit"], 8);
        assert_eq!(record["capture_report"]["failed_root_walks"], 0);
    }

    #[test]
    fn a_receipt_for_another_rom_fails_the_build() {
        use fn64_discover::boot_capture::{
            BootInputScheduleV1, RspLaunchPolicyV1, BOOT_CAPTURE_RECEIPT_SCHEMA_V1,
        };
        let mut bytes = vec![0u8; 0x2000];
        bytes[..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        bytes[8..12].copy_from_slice(&0x8000_0400u32.to_be_bytes());
        let rom = fn64_discover::normalize(&bytes).unwrap();
        let wrong_receipt = BootCaptureReceiptV1 {
            schema: BOOT_CAPTURE_RECEIPT_SCHEMA_V1.to_owned(),
            normalized_rom_sha256: "0".repeat(64),
            instruction_budget: 20_000_000,
            retired_instructions: 10,
            rsp_launch_policy: RspLaunchPolicyV1::StopAtFirstLaunch,
            rsp_modeled_tasks: 0,
            input_schedule: BootInputScheduleV1::Neutral,
            vi_cadence: Default::default(),
            superseded_banks: 0,
            deterministic_runs: 2,
            banks: Vec::new(),
        };
        let err = validate_boot_capture_receipt(&wrong_receipt, &rom).unwrap_err();
        let (record, _) = failure_record(BuildProfile::PlayNative, BuildError::Failed(err.to_string()));
        assert_eq!(record["status"], "error");
        assert!(record["refusal"].is_null());
    }

    #[test]
    fn observed_store_cli_flags_enforce_constraints_and_bind_plan_digest() {
        use clap::Parser;
        use fn64_cpu_runtime::{
            ObservedPlanPageV1, ObservedPlanV1, OBSERVED_PLAN_SCHEMA_V1,
        };
        use std::collections::BTreeMap;

        for policy in ["refuse", "dynamic"] {
            let args = vec![
                "--rom=input",
                "--probe-artifacts=records",
                "--out=output",
                "--overlays",
                policy,
                "--observed-store=/tmp/obs",
            ]
            .into_iter()
            .map(std::ffi::OsString::from)
            .collect::<Vec<_>>();
            let err = crate::commands::build_aot_probe::run(args).unwrap_err();
            assert!(
                format!("{err:?}").contains("--observed-store needs --overlays native"),
                "{policy}: {err:?}"
            );
        }

        let no_store = vec![
            "--rom=input",
            "--probe-artifacts=records",
            "--out=output",
            "--overlays=native",
            "--observed-words=4096",
        ]
        .into_iter()
        .map(std::ffi::OsString::from)
        .collect::<Vec<_>>();
        let err = crate::commands::build_aot_probe::run(no_store).unwrap_err();
        assert!(format!("{err:?}").contains("--observed-words/--observed-images require --observed-store"));

        let resident = MaterializedPackedBank {
            bank: "boot".into(),
            bank_id: 1,
            blocks: Vec::new(),
        };
        let plan = OverlayPlan::resident_only(&resident);
        let mut obs_plan = ObservedPlanV1 {
            schema: OBSERVED_PLAN_SCHEMA_V1.to_owned(),
            rom_sha256: "a".repeat(64),
            word_limit: 8192,
            image_limit: 16,
            total_dynamic_instructions: 50_000,
            plan_sha256: String::new(),
            pages: vec![ObservedPlanPageV1 {
                va_start: 0x8020_0000,
                pa_start: 0x0020_0000,
                byte_len: 4096,
                page_sha256: "1".repeat(64),
                executed_instructions: 50_000,
                executions: 1000,
                admissions: 1,
                executed_words: 16,
                multi_version: false,
            }],
        };
        obs_plan.plan_sha256 = obs_plan.compute_plan_sha256();
        let expected_digest = obs_plan.plan_sha256.clone();

        let loaded = LoadedObservedStore {
            plan: obs_plan,
            stats: None,
            page_bytes: BTreeMap::new(),
            missing_or_corrupt_blobs: 0,
        };
        let args = Args::parse_from([
            "build-aot-probe",
            "--rom=input",
            "--probe-artifacts=records",
            "--out=output",
            "--overlays=native",
            "--observed-store=/tmp/obs",
            "--observed-words=8192",
            "--observed-images=16",
        ]);
        let mut b = built(&plan, [4; 32]);
        b.observed_store = Some(&loaded);
        let record = b.record(&args, "0123abcd", "false");
        assert_eq!(record["observed_plan_digest"], expected_digest);
        assert_eq!(record["observed_report"]["plan_sha256"], expected_digest);
        assert_eq!(record["observed_report"]["word_limit"], 8192);
        assert_eq!(record["observed_report"]["image_limit"], 16);
        assert_eq!(record["observed_report"]["plan_pages"], 1);
    }

    #[test]
    fn shard_backend_auto_prefers_c_and_falls_back_cleanly_to_rust() {
        let fake_clang = || {
            Ok(DetectedCompiler {
                path: std::path::PathBuf::from("/usr/bin/clang"),
                flavor: c_object::CompilerFlavor::Clang,
                target_triple: "aarch64-apple-darwin".to_owned(),
                version_output: "Apple clang version 21.0.0".to_owned(),
                flags: vec!["-std=c99".to_owned(), "-O2".to_owned(), "-c".to_owned()],
            })
        };
        let missing = || Err("no C compiler".to_owned());

        let (backend, compiler) = resolve_shard_backend_with(
            ShardBackend::Auto,
            OverlayPolicy::Native,
            false,
            true,
            fake_clang,
        )
        .unwrap();
        assert_eq!(backend, ResolvedShardBackend::C);
        assert!(compiler.is_some());

        let (backend, compiler) = resolve_shard_backend_with(
            ShardBackend::Auto,
            OverlayPolicy::Native,
            false,
            true,
            missing,
        )
        .unwrap();
        assert_eq!(backend, ResolvedShardBackend::Rust);
        assert!(compiler.is_none());

        for (overlays, driver_cache, timing_is_block) in [
            (OverlayPolicy::Refuse, false, true),
            (OverlayPolicy::Dynamic, false, true),
            (OverlayPolicy::Native, true, true),
            (OverlayPolicy::Native, false, false),
        ] {
            let (backend, compiler) = resolve_shard_backend_with(
                ShardBackend::Auto,
                overlays,
                driver_cache,
                timing_is_block,
                || panic!("probe should not run when mode requires Rust shards"),
            )
            .unwrap();
            assert_eq!(backend, ResolvedShardBackend::Rust);
            assert!(compiler.is_none());
        }

        let (backend, compiler) = resolve_shard_backend_with(
            ShardBackend::Rust,
            OverlayPolicy::Native,
            false,
            true,
            || panic!("explicit Rust backend must not probe for a C compiler"),
        )
        .unwrap();
        assert_eq!(backend, ResolvedShardBackend::Rust);
        assert!(compiler.is_none());

        assert!(resolve_shard_backend_with(
            ShardBackend::C,
            OverlayPolicy::Native,
            false,
            true,
            missing,
        )
        .is_err());
    }

    #[test]
    fn program_artifact_identity_matches_across_c_and_rust_shard_backends() {
        use clap::Parser;
        let plan = overlay_banks::tests::plan_with_two_images();
        let banks = plan.banks();
        let rust_shards = plan.emit_with_backend(ResolvedShardBackend::Rust).unwrap();
        let c_shards = plan.emit_with_backend(ResolvedShardBackend::C).unwrap();
        let rust_units = plan_compile_units_for_field(&rust_shards, plan.first_unproven_bank_index());
        let c_units = plan_compile_units_for_field(&c_shards, plan.first_unproven_bank_index());

        let extract_artifact = |driver: &str| {
            driver
                .split_once("ProgramArtifactIdentity::new(")
                .expect("driver stamps ProgramArtifactIdentity")
                .1
                .split_once(')')
                .unwrap()
                .0
                .to_owned()
        };

        let args = Args::parse_from([
            "build-aot-probe",
            "--rom=input",
            "--probe-artifacts=records",
            "--out=output",
            "--host=shell",
            "--profile=play-native",
            "--overlays=native",
        ]);
        let rust_driver = render_field_driver(
            &rust_units,
            &rust_shards,
            &banks,
            &plan,
            [9; 32],
            &args,
            "0123abcd",
            "false",
        );
        let c_driver = render_field_driver(
            &c_units,
            &c_shards,
            &banks,
            &plan,
            [9; 32],
            &args,
            "0123abcd",
            "false",
        );
        assert!(rust_driver.contains("ShardRunner"));
        assert!(c_driver.contains("fn64_cpu_runtime::c_turn::Shard"));
        assert_eq!(
            extract_artifact(&rust_driver),
            extract_artifact(&c_driver),
            "macOS C-shard peer and Windows Rust-shard peer must share ProgramArtifactIdentity"
        );

        let mut other_banks = banks.clone();
        other_banks[0].blocks[0].words[0] ^= 1;
        let mutated_driver = render_field_driver(
            &c_units,
            &c_shards,
            &other_banks,
            &plan,
            [9; 32],
            &args,
            "0123abcd",
            "false",
        );
        assert_ne!(
            extract_artifact(&c_driver),
            extract_artifact(&mutated_driver),
            "mutating guest code words must change ProgramArtifactIdentity"
        );
    }
}
