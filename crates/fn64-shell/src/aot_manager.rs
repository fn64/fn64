//! Compiles ROMs to native code on this machine and finds the results.
//!
//! A native game is this shell linked with one ROM's generated code
//! ([`crate::native_program`]). The builder is `fn64-discover build-aot-probe
//! --host shell`, run as a disposable subprocess from a prebuilt *engine*
//! directory that `scripts/install-desktop-app.sh` (Unix) or
//! `scripts/install-desktop-app.py` (Windows x86_64 MSVC / cross-platform)
//! publishes per revision, so compiling a game needs `rustc` and the host
//! linker (MSVC Build Tools on Windows) but neither Cargo nor a checkout.
//!
//! ```text
//! aot-engine/<revision>/{fn64-discover[.exe], shell.jsonl, engine.json, target/}
//! aot-cache/<rom sha256>/fn64-<rom sha256>[.exe]  the native game
//! aot-cache/<rom sha256>/fn64-<rom sha256>.json   its receipt, written last
//! aot-cache/<rom sha256>/failed.json              why a build/trial identity was rejected
//! aot-cache/<rom sha256>/crashed.json             whether the active build crashed twice early
//! aot-cache/<rom sha256>/trial.json               how often it was tried, and whether it passed
//! aot-cache/<rom sha256>/declined                 the build the player left for Instant Play
//! aot-cache/<rom sha256>/{starting,crashed}-*     see [`crate::native_start`]
//! aot-cache/<rom sha256>/s/<rev10>/               an unfinished build's shards
//! ```
//!
//! What to do and when is decided by [`crate::aot_policy`]; this module
//! builds, publishes, tries and cleans up. A finished build is offered only
//! once it passed its trial ([`crate::aot_trial`]). `trial.json` and `declined`
//! name the executable they are about by digest, so they never speak for
//! another build. A game keeps one build: the next engine's
//! replaces it once published. Nothing outside `aot-cache` is ever deleted, and
//! no link inside it is followed: see [`Cache::own`].
//!
//! The executable contains code derived from the user's own ROM: these
//! directories are private and nothing here may be distributed.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, TryLockError};
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use fn64_ui::couch::{BuildConcurrency, BuildQueueStage, EngineMode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[cfg(not(windows))]
use crate::aot_guard::{self, Guarded};
#[cfg(windows)]
use crate::aot_guard;
use crate::aot_policy::{
    self, BesideGame, Build, Job, Pace, Play, Reason, Rules, Source, Standing, Step, Work,
};
use crate::aot_trial::{self, End, Outcome, Progress, Verdict};
#[cfg(unix)]
use crate::native_start::{self, Marker, Next};
#[cfg(not(unix))]
use crate::native_start;
use crate::profile_paths::ProfilePaths;
use crate::profile_state::{Lease, ProfileState};
use crate::relaunch::PLAYERS_GAME_FLAG;

pub(crate) mod cli_build;
mod disk_space;
mod engine_manifest;
pub(crate) mod installer;
pub(crate) mod setup_plan;
pub(crate) mod zstd_tar;

use self::disk_space::free_space;
use self::engine_manifest::ResolvedEngineManifest;

const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
/// How soon builds notice what another window of the profile does.
const PLAY_POLL: Duration = Duration::from_millis(250);
const RECEIPT_SCHEMA: &str = "fn64.native-game.v1";
#[cfg(windows)]
const BUILDER: &str = "fn64-discover.exe";
#[cfg(not(windows))]
const BUILDER: &str = "fn64-discover";
#[cfg(windows)]
const INSTALL_REMEDY: &str = "run python scripts/install-desktop-app.py";
#[cfg(not(windows))]
const INSTALL_REMEDY: &str = "run scripts/install-desktop-app.sh";
const HOST_RECORDS: &str = "shell.jsonl";
const ENGINE_MANIFEST: &str = "engine.json";
const FAILURE_SCHEMA: &str = "fn64.native-game-failure.v1";
const CRASH_SCHEMA: &str = "fn64.native-game-crash.v1";
const TRIAL_SCHEMA: &str = "fn64.native-game-trial.v1";
/// How long a trial may be silent, from its start or its last report. The
/// longest wait is the first: the game is read and analysed before it plays.
/// Ten fields take a slow computer a few seconds.
const TRIAL_PATIENCE: Duration = Duration::from_secs(60);
const STAGING_PREFIX: &str = ".b-";
const LEGACY_STAGING_PREFIX: &str = ".build-";
/// Held while building or cleaning up a game. Empty, or it asks its holder,
/// and whoever waits for it by then, to stop.
const BUILD_LOCK: &str = "build.lock";
/// Sibling stop signal used on Windows where mandatory file locks prevent
/// another process from writing directly to a locked `build.lock`.
#[cfg(windows)]
const BUILD_STOP_MARKER: &str = "build.stop";
/// Held while replacing a finished game, and while starting it.
const PUBLISH_LOCK: &str = "publish.lock";
/// The builder's `--overlays` and `--profile`. Changing one makes every
/// earlier build another engine's.
const OVERLAYS: &str = "native";
const PROFILE: &str = "play-native";
/// The builder's folder of finished shards inside its `TMPDIR`. A shard is
/// renamed into it whole and checked on every use, so it survives a kill.
const SHARD_CACHE: &str = "r1";
const SCRATCH_DIR: &str = "s";
const LEGACY_SCRATCH_DIR: &str = "scratch";
/// Sanitized prefix length of `engine_revision` used for `s/<rev10>` so Windows
/// MSVC `link.exe` shard paths stay well under `MAX_PATH` (260 chars). Full
/// revision validation remains enforced by `engine.json` and cache receipts.
const SCRATCH_REVISION_PREFIX_LEN: usize = 10;

fn scratch_revision_dir(revision: &str) -> String {
    let sanitized: String = revision
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
        .take(SCRATCH_REVISION_PREFIX_LEN)
        .collect();
    if sanitized.is_empty() {
        "none".to_owned()
    } else {
        sanitized
    }
}
/// No build starts with less than this many bytes free. A shard averages 6 MB
/// (820 in a development cache) and the largest games have around 100, so a
/// build with its final link may take 1 GB. Up to four run at once, which
/// should leave 1 GB for saves and everything else. That is an estimate:
/// nothing reserves the space or stops a build that takes more.
const FREE_SPACE_FLOOR: u64 = 5_000_000_000;

/// The engine this process belongs to; `None` for a build nothing stamped,
/// which can neither compile games nor trust compiled ones.
pub fn engine_revision() -> Option<&'static str> {
    std::str::from_utf8(crate::ENGINE_REVISION)
        .ok()
        .filter(|revision| !revision.is_empty())
}

/// What ROM image a native AOT build, cache lookup, or launch operates on.
///
/// Base ROM files on disk are never modified. Soft patches and mod profiles
/// materialize the post-patch normalized `.z64` image strictly in memory and
/// key `aot-cache/<effective-sha>/` by that effective SHA-256.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum EffectiveRomSource {
    BaseRom(PathBuf),
    SoftPatch {
        rom: PathBuf,
        patch: PathBuf,
    },
    ModProfile {
        rom: PathBuf,
        profile: PathBuf,
        approved_receipt: Option<String>,
        render_backend: crate::cli::RenderBackendKind,
    },
}

impl EffectiveRomSource {
    pub fn from_knobs(knobs: &crate::cli::Knobs) -> Option<Self> {
        let rom = knobs.rom.as_ref()?;
        let rom = std::path::absolute(rom).unwrap_or_else(|_| rom.to_path_buf());
        if let Some(profile) = &knobs.mod_profile {
            let profile = std::path::absolute(profile).unwrap_or_else(|_| profile.to_path_buf());
            return Some(Self::ModProfile {
                rom,
                profile,
                approved_receipt: knobs.approved_mod_receipt.clone(),
                render_backend: knobs.render.backend,
            });
        }
        if let Some(patch) = &knobs.patch {
            let patch = std::path::absolute(patch).unwrap_or_else(|_| patch.to_path_buf());
            return Some(Self::SoftPatch { rom, patch });
        }
        Some(Self::BaseRom(rom))
    }

    pub fn base_rom_path(&self) -> &Path {
        match self {
            Self::BaseRom(rom)
            | Self::SoftPatch { rom, .. }
            | Self::ModProfile { rom, .. } => rom,
        }
    }

    pub fn display_label(&self) -> String {
        match self {
            Self::BaseRom(rom) => rom.display().to_string(),
            Self::SoftPatch { rom, patch } => {
                format!("{} + {}", rom.display(), patch.display())
            }
            Self::ModProfile { rom, profile, .. } => {
                format!("{} [{}]", rom.display(), profile.display())
            }
        }
    }
}

/// Optional provenance metadata recorded in `aot-cache/<effective-sha>/fn64-<effective-sha>.json`
/// for soft-patched ROMs and mod profiles (omitted for base ROM builds).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NativeBuildProvenance {
    SoftPatch {
        source_sha256: String,
        patch_sha256: String,
        derived_sha256: String,
        format: String,
    },
    ModProfile {
        profile_id: String,
        source_sha256: String,
        derived_sha256: String,
        receipt_sha256: String,
        simulation_policy_sha256: String,
        patch_steps_sha256: Vec<String>,
    },
}

/// Resolved effective ROM identity and provenance for launch / cache lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveRomIdentity {
    pub effective_sha256: String,
    pub source_sha256: String,
    pub provenance: Option<NativeBuildProvenance>,
    pub approved_mod_receipt: Option<String>,
}

/// Compute the post-patch effective normalized ROM SHA-256 and provenance for
/// `target` without mutating any ROM file on disk.
pub fn effective_rom_identity(
    paths: &ProfilePaths,
    target: &EffectiveRomSource,
) -> Result<EffectiveRomIdentity, String> {
    let image = RomImage::read_target(target, paths)?;
    let (source_sha256, approved_mod_receipt) = match &image.provenance {
        None => (image.sha256.clone(), None),
        Some(NativeBuildProvenance::SoftPatch { source_sha256, .. }) => {
            (source_sha256.clone(), None)
        }
        Some(NativeBuildProvenance::ModProfile {
            source_sha256,
            receipt_sha256,
            ..
        }) => (source_sha256.clone(), Some(receipt_sha256.clone())),
    };
    Ok(EffectiveRomIdentity {
        effective_sha256: image.sha256,
        source_sha256,
        provenance: image.provenance,
        approved_mod_receipt,
    })
}

/// SHA-256 (hex) of a ROM's normalized bytes, whatever its byte order on disk.
pub fn rom_sha256(rom: &Path) -> Result<String, String> {
    RomImage::read(rom).map(|image| image.sha256)
}

/// One read of a ROM image (base, soft-patched, or mod-profiled). A build
/// digests and compiles these bytes, never the path again, so replacing the
/// file cannot file one game under another.
struct RomImage {
    bytes: Vec<u8>,
    sha256: String,
    provenance: Option<NativeBuildProvenance>,
}

impl RomImage {
    fn read(rom: &Path) -> Result<Self, String> {
        let image = fn64_rom_intake::ingest_rom_file(rom).map_err(|error| error.to_string())?;
        Ok(Self {
            sha256: image.sha256,
            bytes: image.bytes,
            provenance: None,
        })
    }

    fn read_target(target: &EffectiveRomSource, outer_paths: &ProfilePaths) -> Result<Self, String> {
        match target {
            EffectiveRomSource::BaseRom(rom) => Self::read(rom),
            EffectiveRomSource::SoftPatch { rom, patch } => {
                let patch_bytes =
                    fn64_rom_intake::read_patch_file(patch).map_err(|e| e.to_string())?;
                if matches!(
                    fn64_rom_intake::detect_patch_format(&patch_bytes),
                    Ok(fn64_rom_intake::PatchFormat::Vcdiff)
                ) {
                    return Err(fn64_rom_intake::PatchError::VcdiffRequiresProfile.to_string());
                }
                let source =
                    fn64_rom_intake::ingest_rom_file(rom).map_err(|e| e.to_string())?;
                let patched =
                    fn64_rom_intake::apply_soft_patch_to_image(&source, &patch_bytes)
                        .map_err(|e| e.to_string())?;
                let provenance = NativeBuildProvenance::SoftPatch {
                    source_sha256: patched.provenance.source_sha256,
                    patch_sha256: patched.provenance.patch_sha256,
                    derived_sha256: patched.provenance.derived_sha256,
                    format: patched.provenance.patch_format.to_string(),
                };
                Ok(Self {
                    sha256: patched.image.sha256,
                    bytes: patched.image.bytes,
                    provenance: Some(provenance),
                })
            }
            EffectiveRomSource::ModProfile {
                rom,
                profile,
                approved_receipt,
                render_backend,
            } => {
                let resolved = crate::mod_profile::resolve_mod_profile(
                    rom,
                    profile,
                    outer_paths,
                    *render_backend,
                    None,
                )
                .map_err(|e| e.to_string())?;
                if let Some(reason) = resolved.native_aot_ineligible_reason() {
                    return Err(reason.to_owned());
                }
                let actual_receipt = resolved.receipt_sha256.to_hex();
                if let Some(pinned) = approved_receipt {
                    if pinned != &actual_receipt {
                        return Err(
                            crate::mod_profile::ModProfileError::ApprovedReceiptPinMismatch {
                                pinned: pinned.clone(),
                                actual: actual_receipt,
                            }
                            .to_string(),
                        );
                    }
                }
                let approved = crate::mod_profile::check_receipt_approved(
                    outer_paths,
                    resolved.receipt_sha256,
                    &resolved.canonical_receipt_bytes,
                )
                .map_err(|e| e.to_string())?;
                if !approved {
                    return Err(crate::mod_profile::ModProfileError::ApprovalRequired {
                        receipt: actual_receipt,
                    }
                    .to_string());
                }
                let patch_steps_sha256 = resolved
                    .patch_steps
                    .iter()
                    .map(|step| crate::mod_profile::encode_hex_32(&step.patch_sha256))
                    .collect();
                let provenance = NativeBuildProvenance::ModProfile {
                    profile_id: resolved.preview.profile_id,
                    source_sha256: resolved.source_sha256.to_hex(),
                    derived_sha256: resolved.derived_sha256.to_hex(),
                    receipt_sha256: actual_receipt,
                    simulation_policy_sha256: resolved.sim_policy_sha256.to_hex(),
                    patch_steps_sha256,
                };
                Ok(Self {
                    sha256: resolved.derived_image.sha256,
                    bytes: resolved.derived_image.bytes,
                    provenance: Some(provenance),
                })
            }
        }
    }
}

fn hex_digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

// Receipts predating timing stamps were all generated for block timing.
fn legacy_timing() -> String {
    "block".to_owned()
}

/// Whether and how the builder compiles startup-capture images.
/// Defaults to `None` so existing receipts remain compatible with no-capture builds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CapturePolicy {
    #[default]
    None,
    Receipt {
        word_limit: usize,
        image_limit: usize,
        receipt_sha256: String,
    },
    LadderV1 {
        word_limit: usize,
        image_limit: usize,
    },
    /// Any non-empty stamp that does not match a known capture format. Never
    /// collides with `None` or any valid policy (including `word_limit: 0`).
    Unrecognized(String),
}

impl CapturePolicy {
    fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    fn is_sha256_hex(value: &str) -> bool {
        value.len() == 64 && value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    fn parse_builder_stamp(raw: &str) -> Self {
        if raw.is_empty() || raw == "none" {
            return Self::None;
        }
        if let Some(rest) = raw.strip_prefix("receipt:") {
            let mut parts = rest.split(':');
            if let (Some(words), Some(images), Some(digest), None) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            {
                if let (Ok(word_limit), Ok(image_limit)) =
                    (words.parse::<usize>(), images.parse::<usize>())
                {
                    if Self::is_sha256_hex(digest) {
                        return Self::Receipt {
                            word_limit,
                            image_limit,
                            receipt_sha256: digest.to_owned(),
                        };
                    }
                }
            }
        }
        if let Some(rest) = raw.strip_prefix("ladder-v1:") {
            let mut parts = rest.split(':');
            if let (Some(words), Some(images), None) = (parts.next(), parts.next(), parts.next()) {
                if let (Ok(word_limit), Ok(image_limit)) =
                    (words.parse::<usize>(), images.parse::<usize>())
                {
                    return Self::LadderV1 {
                        word_limit,
                        image_limit,
                    };
                }
            }
        }
        Self::Unrecognized(raw.to_owned())
    }
}

/// Optional digest of an observed execution plan bound into a native build.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
struct ObservedPlanDigest(Option<String>);

impl ObservedPlanDigest {
    fn none() -> Self {
        Self(None)
    }

    fn is_none(&self) -> bool {
        self.0.is_none()
    }
}

const OBSERVED_PLAN_SCHEMA: &str = "fn64.observed-plan.v1";

#[derive(Deserialize)]
struct PersistedObservedPlanPage {
    va_start: u32,
    pa_start: u32,
    byte_len: u32,
    page_sha256: String,
    multi_version: bool,
}

#[derive(Deserialize)]
struct PersistedObservedPlan {
    schema: String,
    rom_sha256: String,
    word_limit: usize,
    image_limit: usize,
    plan_sha256: String,
    pages: Vec<PersistedObservedPlanPage>,
}

fn update_len_prefixed_sha256(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

fn compute_observed_plan_sha256(plan: &PersistedObservedPlan) -> String {
    let mut hasher = Sha256::new();
    update_len_prefixed_sha256(&mut hasher, b"fn64.observed-plan-identity.v1");
    update_len_prefixed_sha256(&mut hasher, plan.schema.as_bytes());
    update_len_prefixed_sha256(&mut hasher, plan.rom_sha256.as_bytes());
    hasher.update((plan.word_limit as u64).to_be_bytes());
    hasher.update((plan.image_limit as u64).to_be_bytes());
    let mut canonical: Vec<&PersistedObservedPlanPage> = plan.pages.iter().collect();
    canonical.sort_by(|a, b| {
        (a.va_start, a.pa_start, a.byte_len, &a.page_sha256, a.multi_version).cmp(&(
            b.va_start,
            b.pa_start,
            b.byte_len,
            &b.page_sha256,
            b.multi_version,
        ))
    });
    hasher.update((canonical.len() as u64).to_be_bytes());
    for page in canonical {
        hasher.update(page.va_start.to_be_bytes());
        hasher.update(page.pa_start.to_be_bytes());
        hasher.update(page.byte_len.to_be_bytes());
        update_len_prefixed_sha256(&mut hasher, page.page_sha256.as_bytes());
        hasher.update([u8::from(page.multi_version)]);
    }
    format!("{:x}", hasher.finalize())
}

/// Read and verify `<observed_dir>/plan.json` for `sha`. Returns `None` if
/// absent, empty, corrupt, for another ROM, or if `plan_sha256` does not match
/// the recomputed digest.
fn read_verified_observed_plan_digest(observed_dir: &Path, sha: &str) -> ObservedPlanDigest {
    let plan_path = observed_dir.join("plan.json");
    let Ok(raw) = std::fs::read(&plan_path) else {
        return ObservedPlanDigest::none();
    };
    let Ok(plan) = serde_json::from_slice::<PersistedObservedPlan>(&raw) else {
        return ObservedPlanDigest::none();
    };
    if plan.schema != OBSERVED_PLAN_SCHEMA
        || plan.rom_sha256 != sha
        || plan.pages.is_empty()
        || !CapturePolicy::is_sha256_hex(&plan.plan_sha256)
    {
        return ObservedPlanDigest::none();
    }
    if compute_observed_plan_sha256(&plan) != plan.plan_sha256 {
        return ObservedPlanDigest::none();
    }
    ObservedPlanDigest(Some(plan.plan_sha256))
}

/// What a build is a build by. The builder reports it, receipts and failures
/// record it, and only an equal one counts for this process. Records from
/// before profile and overlays were kept are another engine's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Identity {
    #[serde(default = "legacy_timing")]
    timing_revision: String,
    engine_revision: String,
    #[serde(default)]
    profile: String,
    #[serde(default)]
    overlays: String,
    #[serde(default, skip_serializing_if = "CapturePolicy::is_none")]
    capture_policy: CapturePolicy,
    #[serde(default, skip_serializing_if = "ObservedPlanDigest::is_none")]
    observed_plan_digest: ObservedPlanDigest,
}

impl Identity {
    /// Whether two identities share the same engine, clock, profile, overlay
    /// policy, and capture policy (ignoring `observed_plan_digest`).
    fn matches_engine(&self, other: &Self) -> bool {
        self.timing_revision == other.timing_revision
            && self.engine_revision == other.engine_revision
            && self.profile == other.profile
            && self.overlays == other.overlays
            && self.capture_policy == other.capture_policy
    }
}

type CacheIdentity = Identity;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct BuildPhaseTimings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    discover_secs: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compile_secs: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    total_secs: Option<f64>,
}

impl BuildPhaseTimings {
    fn is_empty(&self) -> bool {
        self.discover_secs.is_none() && self.compile_secs.is_none() && self.total_secs.is_none()
    }
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    schema: String,
    #[serde(flatten)]
    identity: Identity,
    executable_sha256: String,
    build_secs: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    phase_timings: Option<BuildPhaseTimings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provenance: Option<NativeBuildProvenance>,
}

#[derive(Serialize, Deserialize)]
struct FailureRecord {
    schema: String,
    #[serde(flatten)]
    identity: Identity,
    reason: String,
}

/// Active-build early-crash verdict (`crashed.json`), stored separately from
/// `failed.json` (Opus R1 B1) under `PUBLISH_LOCK` so a failed observed-plan
/// build can never erase a crashed native build's verdict, and a crash verdict
/// can never erase a refused plan's failure.
#[derive(Serialize, Deserialize)]
struct CrashRecord {
    schema: String,
    executable_sha256: String,
    #[serde(flatten)]
    identity: Identity,
    reason: String,
}

/// The trials of one executable. A refusal is also recorded here beside the
/// executable digest so a later observed-plan failure in `failed.json` can
/// never revive a trial-refused build back into `Standing::Untried` (Opus R2-1).
#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct TrialRecord {
    schema: String,
    executable_sha256: String,
    /// Those that were not interrupted.
    attempts: u32,
    passed: Option<Passed>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refused: Option<String>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Passed {
    fields: u32,
    /// Every picture was one flat colour, on the dynamic engine as well.
    flat: bool,
}

/// Finished native games for one engine revision and overlay policy.
#[derive(Clone)]
struct Cache {
    root: PathBuf,
    revision: String,
    overlays: &'static str,
    capture_policy: CapturePolicy,
    observed_plan_digest: ObservedPlanDigest,
}

impl Cache {
    fn new(root: PathBuf, revision: &str) -> Self {
        Self {
            root,
            revision: revision.to_owned(),
            overlays: OVERLAYS,
            capture_policy: CapturePolicy::None,
            observed_plan_digest: ObservedPlanDigest::none(),
        }
    }

    fn dir(&self, sha: &str) -> PathBuf {
        self.root.join(sha)
    }

    fn executable(&self, sha: &str) -> PathBuf {
        self.dir(sha)
            .join(native_executable_name(&format!("fn64-{sha}")))
    }

    fn receipt(&self, sha: &str) -> PathBuf {
        self.dir(sha).join(format!("fn64-{sha}.json"))
    }

    #[cfg(windows)]
    fn stop_marker(&self, sha: &str) -> PathBuf {
        self.dir(sha).join(BUILD_STOP_MARKER)
    }

    fn failure(&self, sha: &str) -> PathBuf {
        self.dir(sha).join("failed.json")
    }

    fn crashed_file(&self, sha: &str) -> PathBuf {
        self.dir(sha).join("crashed.json")
    }

    fn trial_file(&self, sha: &str) -> PathBuf {
        self.dir(sha).join("trial.json")
    }

    fn declined(&self, sha: &str) -> PathBuf {
        self.dir(sha).join("declined")
    }

    /// Unfinished work on `sha`, one folder per engine revision.
    fn scratch(&self, sha: &str) -> PathBuf {
        self.dir(sha).join(SCRATCH_DIR)
    }

    /// Legacy per-game scratch folder swept on cleanup after migration to `s/`.
    fn legacy_scratch(&self, sha: &str) -> PathBuf {
        self.dir(sha).join(LEGACY_SCRATCH_DIR)
    }

    fn scratch_for_revision(&self, sha: &str) -> PathBuf {
        self.scratch(sha).join(scratch_revision_dir(&self.revision))
    }

    /// Private runtime-observed code store for `sha`.
    fn observed_dir(&self, sha: &str) -> PathBuf {
        self.dir(sha).join("observed")
    }

    /// Staged observed-plan upgrade candidate for `sha`, compiled and trialed
    /// without retiring the currently active working native build.
    fn refresh_dir(&self, sha: &str) -> PathBuf {
        self.dir(sha).join("refresh")
    }

    fn refresh_executable(&self, sha: &str) -> PathBuf {
        self.refresh_dir(sha)
            .join(native_executable_name(&format!("fn64-{sha}")))
    }

    fn refresh_receipt(&self, sha: &str) -> PathBuf {
        self.refresh_dir(sha).join(format!("fn64-{sha}.json"))
    }

    fn refresh_trial_file(&self, sha: &str) -> PathBuf {
        self.refresh_dir(sha).join("trial.json")
    }

    /// Sum the byte footprint of regular files beneath `path` without following
    /// symlinks and without mutating or deleting anything.
    fn footprint(&self) -> (u64, usize) {
        cache_footprint_bytes(&self.root)
    }

    /// Inspect trial outcome, recorded build duration, failure reason, and
    /// disk bytes for one ROM's cache folder without modifying cache state.
    fn inspect_meta(&self, sha: &str) -> GameCacheMeta {
        let dir = self.dir(sha);
        let cache_bytes = dir_size_no_symlinks(&dir);
        let expected = self.identity_for(sha);
        let receipt = self
            .intact_exact(sha, &expected)
            .or_else(|| self.intact_for_engine(sha, &expected))
            .or_else(|| self.read_receipt(sha));
        let build_secs = receipt.as_ref().map(|r| r.build_secs);
        let failure_record = self.read_failure(sha);
        let mut failure_reason = failure_record
            .as_ref()
            .filter(|f| f.identity == expected)
            .map(|f| f.reason.clone());
        let trial = if let Some(ref build) = receipt {
            if let Some(crash) = self.active_crash_reason(sha, build) {
                failure_reason = Some(crash);
            }
            let record = self.trials(sha, &build.executable_sha256);
            if let Some(reason) = record.refused {
                if failure_reason.is_none() {
                    failure_reason = Some(reason.clone());
                }
                TrialSummary::Refused {
                    reason,
                    attempts: record.attempts,
                }
            } else if let Some(passed) = record.passed {
                TrialSummary::Passed {
                    fields: passed.fields,
                    flat: passed.flat,
                }
            } else if record.attempts > 0 {
                if record.attempts >= aot_trial::ATTEMPTS && failure_reason.is_none() {
                    failure_reason = Some(format!("{} tests of it did not finish", record.attempts));
                }
                TrialSummary::Undecided {
                    attempts: record.attempts,
                    max_attempts: aot_trial::ATTEMPTS,
                }
            } else {
                TrialSummary::NotTested
            }
        } else {
            TrialSummary::NotTested
        };
        GameCacheMeta {
            trial,
            build_secs,
            failure_reason,
            cache_bytes,
        }
    }

    /// Whether this engine could have stored a build here.
    fn has_any(&self) -> bool {
        !self.revision.is_empty() && exists(&self.root).unwrap_or(false)
    }

    fn observed_plan_digest_for(&self, sha: &str) -> ObservedPlanDigest {
        if self.observed_plan_digest.0.is_some() {
            return self.observed_plan_digest.clone();
        }
        if self.overlays != "native" {
            return ObservedPlanDigest::none();
        }
        read_verified_observed_plan_digest(&self.observed_dir(sha), sha)
    }

    fn identity_for(&self, sha: &str) -> CacheIdentity {
        CacheIdentity {
            timing_revision: fn64_boot_harness::field_replay::TIMING_REVISION.to_owned(),
            engine_revision: self.revision.clone(),
            profile: PROFILE.to_owned(),
            overlays: self.overlays.to_owned(),
            capture_policy: self.capture_policy.clone(),
            observed_plan_digest: self.observed_plan_digest_for(sha),
        }
    }

    /// Make sure `folder` exists and is this cache's own. A link on the way to
    /// it would lead writes and deletions somewhere else, so it is refused.
    fn own(&self, folder: &Path) -> std::io::Result<()> {
        if let Some(parent) = self.root.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let inside = folder.strip_prefix(&self.root).expect("a cache folder");
        let mut at = self.root.clone();
        let mut names = inside.iter();
        loop {
            match private_dir(&at) {
                Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
                    return Err(error);
                }
                Err(_) if !std::fs::symlink_metadata(&at)?.is_dir() => {
                    return Err(std::io::Error::other(format!(
                        "{} is a link or a file; fn64 leaves it alone",
                        at.display()
                    )));
                }
                _ => {}
            }
            match names.next() {
                Some(name) => at.push(name),
                None => return Ok(()),
            }
        }
    }

    /// Open one of the lock files of `sha`.
    fn lock_file(&self, sha: &str, name: &str) -> std::io::Result<File> {
        self.own(&self.dir(sha))?;
        let mut options = File::options();
        options.create(true).truncate(false).write(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NOFOLLOW);
        options.open(self.dir(sha).join(name))
    }

    fn read_receipt(&self, sha: &str) -> Option<Receipt> {
        serde_json::from_slice(&std::fs::read(self.receipt(sha)).ok()?).ok()
    }

    fn read_refresh_receipt(&self, sha: &str) -> Option<Receipt> {
        serde_json::from_slice(&std::fs::read(self.refresh_receipt(sha)).ok()?).ok()
    }

    fn read_failure(&self, sha: &str) -> Option<FailureRecord> {
        std::fs::read(self.failure(sha))
            .ok()
            .and_then(|text| serde_json::from_slice::<FailureRecord>(&text).ok())
            .filter(|failure| failure.schema == FAILURE_SCHEMA)
    }

    fn read_active_crash(&self, sha: &str) -> Option<CrashRecord> {
        std::fs::read(self.crashed_file(sha))
            .ok()
            .and_then(|text| serde_json::from_slice::<CrashRecord>(&text).ok())
            .filter(|crash| crash.schema == CRASH_SCHEMA)
    }

    fn active_crash_reason(&self, sha: &str, receipt: &Receipt) -> Option<String> {
        self.read_active_crash(sha)
            .filter(|crash| {
                crash.executable_sha256 == receipt.executable_sha256
                    || crash.identity == receipt.identity
            })
            .map(|crash| crash.reason)
    }

    fn standing(&self, sha: &str) -> Standing {
        let expected = self.identity_for(sha);
        self.standing_for(sha, &expected)
    }

    fn standing_for(&self, sha: &str, expected: &CacheIdentity) -> Standing {
        let failure_record = self.read_failure(sha);
        let failure_for_expected = failure_record
            .as_ref()
            .filter(|failure| failure.identity == *expected);

        if let Some(build) = self.intact_exact(sha, expected) {
            // First: a build that crashed early or failed its trial is still there.
            if let Some(reason) = self.active_crash_reason(sha, &build) {
                return Standing::Failed(reason);
            }
            if let Some(failure) = failure_for_expected {
                return Standing::Failed(failure.reason.clone());
            }
            let executable = &build.executable_sha256;
            let trials = self.trials(sha, executable);
            return if let Some(reason) = trials.refused {
                Standing::Failed(reason)
            } else if trials.passed.is_none() && trials.attempts >= aot_trial::ATTEMPTS {
                // Nobody recorded a failure if fn64 itself ended every time.
                Standing::Failed(format!("{} tests of it did not finish", trials.attempts))
            } else if trials.passed.is_none() {
                Standing::Untried
            } else if std::fs::read_to_string(self.declined(sha))
                .is_ok_and(|text| text == *executable)
            {
                Standing::Declined
            } else {
                Standing::Current
            };
        }

        // N2 + S1: If an intact, non-crashed, non-failed build for this engine
        // already exists and only `observed_plan_digest` differs:
        // - S1: if it is still awaiting its trial, try it first instead of
        //   discarding a finished build when a session flushes `plan.json`.
        // - N2: if it already passed its trial, keep it active while compiling
        //   and trialing the upgrade in `refresh/` (`RefreshObserved` / `RefreshUntried`).
        if let Some(active) = self.intact_for_engine(sha, expected) {
            let trials = self.trials(sha, &active.executable_sha256);
            let ruled_out = self.active_crash_reason(sha, &active).is_some()
                || trials.refused.is_some()
                || failure_record
                    .as_ref()
                    .is_some_and(|failure| failure.identity == active.identity);
            if !ruled_out {
                if trials.passed.is_none() {
                    if trials.attempts < aot_trial::ATTEMPTS {
                        return Standing::Untried;
                    }
                } else {
                    if std::fs::read_to_string(self.declined(sha))
                        .is_ok_and(|text| text == active.executable_sha256)
                    {
                        return Standing::Declined;
                    }
                    if expected.observed_plan_digest.is_none() || failure_for_expected.is_some() {
                        return Standing::Current;
                    }
                    if let Some(candidate) = self.intact_refresh(sha, expected) {
                        let cand_trials = self.refresh_trials(sha, &candidate.executable_sha256);
                        if cand_trials.passed.is_none()
                            && cand_trials.attempts >= aot_trial::ATTEMPTS
                        {
                            return Standing::Current;
                        }
                        return Standing::RefreshUntried;
                    }
                    return Standing::RefreshObserved;
                }
            }
        }

        if let Some(failure) = failure_for_expected {
            return Standing::Failed(failure.reason.clone());
        }
        match self.read_receipt(sha) {
            Some(_) => Standing::Stale,
            None => Standing::Missing,
        }
    }

    /// What the trials of `executable`, the build of `sha`, came to so far.
    fn trials(&self, sha: &str, executable: &str) -> TrialRecord {
        self.trials_at(&self.trial_file(sha), executable)
    }

    fn refresh_trials(&self, sha: &str, executable: &str) -> TrialRecord {
        self.trials_at(&self.refresh_trial_file(sha), executable)
    }

    fn trials_at(&self, path: &Path, executable: &str) -> TrialRecord {
        std::fs::read(path)
            .ok()
            .and_then(|text| serde_json::from_slice::<TrialRecord>(&text).ok())
            .filter(|record| {
                record.schema == TRIAL_SCHEMA && record.executable_sha256 == executable
            })
            .unwrap_or_else(|| TrialRecord {
                schema: TRIAL_SCHEMA.to_owned(),
                executable_sha256: executable.to_owned(),
                attempts: 0,
                passed: None,
                refused: None,
            })
    }

    /// Whole or not at all, so a launch never reads half of it.
    fn record_trial(&self, sha: &str, record: &TrialRecord) -> std::io::Result<()> {
        self.record_trial_at(&self.trial_file(sha), record)
    }

    fn record_refresh_trial(&self, sha: &str, record: &TrialRecord) -> std::io::Result<()> {
        self.own(&self.refresh_dir(sha))?;
        self.record_trial_at(&self.refresh_trial_file(sha), record)
    }

    fn record_trial_at(&self, path: &Path, record: &TrialRecord) -> std::io::Result<()> {
        use std::io::Write as _;
        let fresh = path.with_extension("new");
        new_file(&fresh)?.write_all(&serde_json::to_vec_pretty(record)?)?;
        replace_file(&fresh, path)
    }

    /// Give a finished build that failed its trials, or crashed for the player,
    /// a fresh start. Returns whether there is one.
    fn forgive(&self, sha: &str) -> std::io::Result<bool> {
        if self.intact(sha).is_none() {
            return Ok(false);
        }
        remove_if_there(&self.trial_file(sha))?;
        native_start::forget(&self.dir(sha), None)?;
        remove_if_there(&self.crashed_file(sha))?;
        remove_if_there(&self.failure(sha))?;
        Ok(true)
    }

    /// Remember that the player wants `sha` on the dynamic engine despite the
    /// native build there is now, or no longer does.
    fn decline(&self, sha: &str, decline: bool) -> std::io::Result<()> {
        use std::io::Write as _;
        if !decline {
            return remove_if_there(&self.declined(sha));
        }
        let build = self.read_receipt(sha).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "there is no native build")
        })?;
        self.own(&self.dir(sha))?;
        new_file(&self.declined(sha))?.write_all(build.executable_sha256.as_bytes())
    }

    #[cfg(test)]
    fn record_failure(&self, sha: &str, reason: &str) -> std::io::Result<()> {
        self.record_failure_for(sha, self.identity_for(sha), reason)
    }

    /// N1: Bind every build/trial failure record to the exact `CacheIdentity`
    /// (including the exact `observed_plan_digest`) that was actually built or
    /// tried, so a newer `observed/plan.json` written while a build was in
    /// flight is never poisoned by the older plan's failure.
    fn record_failure_for(
        &self,
        sha: &str,
        identity: CacheIdentity,
        reason: &str,
    ) -> std::io::Result<()> {
        use std::io::Write as _;
        let record = FailureRecord {
            schema: FAILURE_SCHEMA.to_owned(),
            identity,
            reason: reason.to_owned(),
        };
        new_file(&self.failure(sha))?.write_all(&serde_json::to_vec_pretty(&record)?)
    }

    /// Opus R1 B1: Store the active native build's early-crash verdict
    /// (`CRASHED_TWICE`) in `crashed.json`, separate from `failed.json` (which
    /// holds compiler/trial rejections under `BUILD_LOCK`). Neither overwrites
    /// the other; `crashed.json` is cleared only when the active build is
    /// replaced or forgiven.
    #[cfg_attr(not(unix), allow(dead_code))]
    fn record_active_crash(
        &self,
        sha: &str,
        receipt: &Receipt,
        reason: &str,
    ) -> std::io::Result<()> {
        use std::io::Write as _;
        let record = CrashRecord {
            schema: CRASH_SCHEMA.to_owned(),
            executable_sha256: receipt.executable_sha256.clone(),
            identity: receipt.identity.clone(),
            reason: reason.to_owned(),
        };
        new_file(&self.crashed_file(sha))?.write_all(&serde_json::to_vec_pretty(&record)?)
    }

    fn clear_refresh(&self, sha: &str) -> std::io::Result<()> {
        let dir = self.refresh_dir(sha);
        if exists(&dir)? {
            self.own(&dir)?;
            std::fs::remove_dir_all(&dir)?;
        }
        Ok(())
    }

    /// The builder's `TMPDIR` for `sha`, holding only shards this engine
    /// finished in an interrupted build. Needs the build lock.
    fn prepare_scratch(&self, sha: &str) -> std::io::Result<PathBuf> {
        let current = self.scratch_for_revision(sha);
        self.own(&current)?;
        self.prune_scratch(sha)?;
        Ok(current)
    }

    /// Leave only finished shards of this engine in `sha`'s scratch folder,
    /// sweeping any legacy `scratch/` folder left by older builds.
    fn prune_scratch(&self, sha: &str) -> std::io::Result<()> {
        if exists(&self.legacy_scratch(sha))? {
            let dir = self.dir(sha);
            self.own(&dir)?;
            remove_children(&dir, |name, _| name == LEGACY_SCRATCH_DIR)?;
        }
        let all = self.scratch(sha);
        let rev_dir = scratch_revision_dir(&self.revision);
        let current = all.join(&rev_dir);
        let shards = current.join(SHARD_CACHE);
        if exists(&all)? {
            self.own(&all)?;
            remove_children(&all, |name, _| name != rev_dir.as_str())?;
        }
        if exists(&current)? {
            self.own(&current)?;
            remove_children(&current, |name, _| name != SHARD_CACHE)?;
        }
        if exists(&shards)? {
            self.own(&shards)?;
            // Only half-written shards are in folders.
            remove_children(&shards, |_, is_dir| is_dir)?;
        }
        Ok(())
    }

    /// Remove what builds killed with their process left behind, except the
    /// shards their successors can use.
    fn sweep(&self) -> std::io::Result<()> {
        if !exists(&self.root)? {
            return Ok(());
        }
        self.own(&self.root)?;
        // Older versions shared one scratch folder between all games.
        remove_children(&self.root, |name, _| name == LEGACY_SCRATCH_DIR)?;
        for game in std::fs::read_dir(&self.root)? {
            let name = game?.file_name();
            let Some(sha) = name.to_str().filter(|name| is_sha256(name)) else {
                continue;
            };
            if let Err(error) = self.sweep_game(sha) {
                eprintln!("[fn64-shell] cannot tidy the native cache: {error}");
            }
        }
        Ok(())
    }

    fn sweep_game(&self, sha: &str) -> std::io::Result<()> {
        let lock = self.lock_file(sha, BUILD_LOCK)?;
        match lock.try_lock() {
            Ok(()) => {
                remove_stagings(&self.dir(sha))?;
                remove_replaced_backups(&self.dir(sha))?;
                let expected = self.identity_for(sha);
                if self.intact_refresh(sha, &expected).is_none() {
                    self.clear_refresh(sha)?;
                }
                self.prune_scratch(sha)
            }
            Err(TryLockError::WouldBlock) => Ok(()),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }

    /// The receipt of the native game for `sha`, if this engine built it with
    /// the exact current identity (including `observed_plan_digest`) and it is
    /// intact.
    fn intact(&self, sha: &str) -> Option<Receipt> {
        self.intact_exact(sha, &self.identity_for(sha))
    }

    fn intact_exact(&self, sha: &str, expected: &CacheIdentity) -> Option<Receipt> {
        let receipt = self.read_receipt(sha)?;
        if receipt.schema != RECEIPT_SCHEMA || receipt.identity != *expected {
            return None;
        }
        let bytes = std::fs::read(self.executable(sha)).ok()?;
        (hex_digest(&bytes) == receipt.executable_sha256).then_some(receipt)
    }

    /// Intact active build for `sha` matching the same engine/clock/profile/
    /// overlay/capture policy (ignoring `observed_plan_digest`).
    fn intact_for_engine(&self, sha: &str, expected: &CacheIdentity) -> Option<Receipt> {
        let receipt = self.read_receipt(sha)?;
        if receipt.schema != RECEIPT_SCHEMA || !receipt.identity.matches_engine(expected) {
            return None;
        }
        let bytes = std::fs::read(self.executable(sha)).ok()?;
        (hex_digest(&bytes) == receipt.executable_sha256).then_some(receipt)
    }

    /// Whether an intact, trial-passed native build for `sha` exists for the
    /// same engine/clock/profile/overlay/capture policy (even if its
    /// `observed_plan_digest` differs from `expected`), and has not itself been
    /// ruled out by `crashed.json` or a failure record for its own identity.
    fn has_working_native(
        &self,
        sha: &str,
        expected: &CacheIdentity,
        failure: Option<&FailureRecord>,
    ) -> Option<Receipt> {
        let receipt = self.intact_for_engine(sha, expected)?;
        if self.active_crash_reason(sha, &receipt).is_some()
            || failure.is_some_and(|record| record.identity == receipt.identity)
        {
            return None;
        }
        let trials = self.trials(sha, &receipt.executable_sha256);
        (trials.refused.is_none() && trials.passed.is_some()).then_some(receipt)
    }

    /// An intact staged observed-plan upgrade candidate for `expected` waiting
    /// in `refresh/` for its out-of-sight trial before atomic swap-in.
    fn intact_refresh(&self, sha: &str, expected: &CacheIdentity) -> Option<Receipt> {
        let receipt = self.read_refresh_receipt(sha)?;
        if receipt.schema != RECEIPT_SCHEMA || receipt.identity != *expected {
            return None;
        }
        let bytes = std::fs::read(self.refresh_executable(sha)).ok()?;
        (hex_digest(&bytes) == receipt.executable_sha256).then_some(receipt)
    }

    /// Return a verified cold Static AOT build (`--overlays native`,
    /// `--profile play-native`, no `CapturePolicy`, and NO machine-local
    /// `PlayObserved` pages) suitable for online room negotiation.
    fn cold_aot_build(&self, sha: &str) -> Option<ColdAotBuild> {
        if self.revision.is_empty() {
            return None;
        }
        let cold_expected = CacheIdentity {
            timing_revision: fn64_boot_harness::field_replay::TIMING_REVISION.to_owned(),
            engine_revision: self.revision.clone(),
            profile: PROFILE.to_owned(),
            overlays: OVERLAYS.to_owned(),
            capture_policy: CapturePolicy::None,
            observed_plan_digest: ObservedPlanDigest::none(),
        };
        let receipt = self.intact_exact(sha, &cold_expected)?;
        // Soft-patched and mod-profiled native builds are strictly offline and
        // never enter online room negotiation.
        if receipt.provenance.is_some() {
            return None;
        }
        if self.active_crash_reason(sha, &receipt).is_some() {
            return None;
        }
        if self
            .read_failure(sha)
            .is_some_and(|failure| failure.identity == receipt.identity)
        {
            return None;
        }
        let trials = self.trials(sha, &receipt.executable_sha256);
        if trials.refused.is_some() || trials.passed.is_none() {
            return None;
        }
        if std::fs::read_to_string(self.declined(sha))
            .is_ok_and(|text| text == receipt.executable_sha256)
        {
            return None;
        }
        if native_start::refusal(&self.dir(sha), &receipt.executable_sha256)
            .ok()
            .flatten()
            .is_some()
        {
            return None;
        }
        Some(ColdAotBuild {
            executable: self.executable(sha),
            key: compute_cold_aot_key(sha, &receipt.identity),
        })
    }

    /// Ask whichever process builds `sha` to stop. Does nothing if none does.
    fn ask_to_stop(&self, sha: &str) -> std::io::Result<()> {
        use std::io::Write as _;
        #[cfg(not(windows))]
        let mut lock = self.lock_file(sha, BUILD_LOCK)?;
        #[cfg(windows)]
        let lock = self.lock_file(sha, BUILD_LOCK)?;
        match lock.try_lock() {
            Ok(()) => Ok(()),
            Err(TryLockError::WouldBlock) => {
                #[cfg(windows)]
                {
                    new_file(&self.stop_marker(sha))?.write_all(b"stop")
                }
                #[cfg(not(windows))]
                {
                    lock.write_all(b"stop")
                }
            }
            Err(TryLockError::Error(error)) => Err(error),
        }
    }

    /// Write the receipt of the finished build at `built` beside it, so a full
    /// disk leaves the earlier build alone.
    #[cfg(test)]
    fn stage(&self, built: &Path, identity: CacheIdentity, build_secs: f64) -> std::io::Result<()> {
        self.stage_with_provenance(built, identity, build_secs, None, None)
    }

    fn stage_with_provenance(
        &self,
        built: &Path,
        identity: CacheIdentity,
        build_secs: f64,
        phase_timings: Option<BuildPhaseTimings>,
        provenance: Option<NativeBuildProvenance>,
    ) -> std::io::Result<()> {
        let receipt = Receipt {
            schema: RECEIPT_SCHEMA.to_owned(),
            identity,
            executable_sha256: hex_digest(&std::fs::read(built)?),
            build_secs,
            phase_timings: phase_timings.filter(|timings| !timings.is_empty()),
            provenance,
        };
        let receipt = serde_json::to_vec_pretty(&receipt)?;
        std::fs::write(staged_receipt(built), receipt)
    }

    /// Move a staged build into place. The receipt goes last and names the
    /// executable's digest, so an interrupted publish is a miss.
    ///
    /// Needs the publish lock. Without it: a launch verifies the old build,
    /// this replaces it, and the launch then starts the new one unverified.
    fn commit(&self, sha: &str, built: &Path) -> std::io::Result<()> {
        replace_file(built, &self.executable(sha))?;
        replace_file(&staged_receipt(built), &self.receipt(sha))?;
        let cleared = remove_if_there(&self.failure(sha))
            .and(remove_if_there(&self.crashed_file(sha)))
            .and(native_start::forget(&self.dir(sha), None));
        if let Err(error) = cleared {
            eprintln!("[fn64-shell] cannot forget an earlier build's failure: {error}");
        }
        Ok(())
    }

    /// Stage an observed-plan upgrade build into `refresh/` without touching
    /// the active working native executable, its receipt, or its trial record.
    /// Needs the build lock.
    fn commit_refresh(&self, sha: &str, built: &Path) -> std::io::Result<()> {
        self.clear_refresh(sha)?;
        self.own(&self.refresh_dir(sha))?;
        replace_file(built, &self.refresh_executable(sha))?;
        replace_file(&staged_receipt(built), &self.refresh_receipt(sha))?;
        Ok(())
    }

    /// Atomically swap a trial-passed `refresh/` upgrade build over the active
    /// native build. Needs both the build lock and the publish lock.
    fn promote_refresh(&self, sha: &str, record: &TrialRecord) -> std::io::Result<()> {
        self.record_refresh_trial(sha, record)?;
        replace_file(&self.refresh_executable(sha), &self.executable(sha))?;
        replace_file(&self.refresh_receipt(sha), &self.receipt(sha))?;
        replace_file(&self.refresh_trial_file(sha), &self.trial_file(sha))?;
        let _ = self.clear_refresh(sha);
        let cleared = remove_if_there(&self.failure(sha))
            .and(remove_if_there(&self.crashed_file(sha)))
            .and(native_start::forget(&self.dir(sha), None));
        if let Err(error) = cleared {
            eprintln!("[fn64-shell] cannot forget an earlier build's failure: {error}");
        }
        Ok(())
    }

    /// The native game for `sha`, held for a launch: it cannot be replaced
    /// before the caller becomes it, which closes the lock, or gives up. What
    /// its earlier starts came to can rule it out: see [`crate::native_start`].
    fn hold_for_launch(&self, sha: &str) -> std::io::Result<Result<Launch, NotNative>> {
        if self.read_receipt(sha).is_none() {
            return Ok(Err(NotNative::NoBuild));
        }
        let lock = self.lock_file(sha, PUBLISH_LOCK)?;
        lock.lock()?;
        match self.standing(sha) {
            Standing::Current | Standing::RefreshObserved | Standing::RefreshUntried => {}
            Standing::Declined => return Ok(Err(NotNative::Declined)),
            Standing::Missing | Standing::Stale | Standing::Untried | Standing::Failed(_) => {
                return Ok(Err(NotNative::NoBuild));
            }
        }
        #[cfg_attr(not(unix), allow(unused_variables))]
        let Some(receipt) = self.read_receipt(sha) else {
            return Ok(Err(NotNative::NoBuild));
        };
        #[cfg(unix)]
        let marker = match native_start::next(&self.dir(sha), &receipt.executable_sha256)? {
            Next::Native(marker) => marker,
            Next::Dynamic => {
                eprintln!(
                    "[fn64-shell] the native build crashed early in the game; \
                     using the dynamic engine this time"
                );
                return Ok(Err(NotNative::CrashedEarly));
            }
            Next::Never => {
                // Opus R1 B1: record the crash in `crashed.json` (separate from
                // `failed.json`) against the exact active executable & identity.
                self.record_active_crash(sha, &receipt, native_start::CRASHED_TWICE)?;
                native_start::forget(&self.dir(sha), None)?;
                return Ok(Err(NotNative::NoBuild));
            }
        };
        Ok(Ok(Launch {
            game: self.executable(sha),
            #[cfg(unix)]
            marker,
            _lock: lock,
        }))
    }

    /// Where `sha` stands, and why a launch now would not be the native game,
    /// if so. Changes nothing.
    ///
    /// The interleaving closed here: a launch in another window records the
    /// second crash and forgets the markers. Without the publish lock, this
    /// could read the standing before that and the markers after it, and find
    /// nothing wrong at either time.
    fn before_restart(&self, sha: &str) -> std::io::Result<(Standing, Option<String>)> {
        let gone = || {
            (
                Standing::Missing,
                Some("it is not there any more".to_owned()),
            )
        };
        if self.read_receipt(sha).is_none() {
            return Ok(gone());
        }
        let lock = self.lock_file(sha, PUBLISH_LOCK)?;
        lock.lock()?;
        let standing = self.standing(sha);
        let refusal = match &standing {
            Standing::Current
            | Standing::RefreshObserved
            | Standing::RefreshUntried
            | Standing::Declined => {
                let Some(build) = self.read_receipt(sha) else {
                    return Ok(gone());
                };
                native_start::refusal(&self.dir(sha), &build.executable_sha256)?
            }
            Standing::Failed(reason) => {
                let reason = reason.clone();
                return Ok((standing, Some(reason)));
            }
            Standing::Untried => Some("it was built again and has to be tested first"),
            Standing::Missing | Standing::Stale => Some("it is not there any more"),
        };
        // The next launch records this. Until then no window should offer it.
        let standing = match refusal {
            Some(native_start::CRASHED_TWICE) => {
                Standing::Failed(native_start::CRASHED_TWICE.to_owned())
            }
            _ => standing,
        };
        Ok((standing, refusal.map(str::to_owned)))
    }

    /// Inspect `sha`'s standing plus whether its active build crashed early once
    /// (meaning the next launch uses Dynamic before trying Native again).
    ///
    /// Uses non-blocking `try_lock` on `PUBLISH_LOCK` so a background shelf scan
    /// never blocks or deadlocks against an in-flight `Launch` handle holding
    /// `PUBLISH_LOCK` on another thread.
    fn scan_standing(&self, sha: &str) -> (Standing, bool) {
        let standing = self.standing(sha);
        if matches!(
            standing,
            Standing::Current
                | Standing::RefreshObserved
                | Standing::RefreshUntried
                | Standing::Declined
        ) {
            let checked = (|| -> std::io::Result<Option<(Standing, bool)>> {
                let lock = self.lock_file(sha, PUBLISH_LOCK)?;
                if lock.try_lock().is_err() {
                    return Ok(None);
                }
                let standing = self.standing(sha);
                let Some(build) = self.read_receipt(sha) else {
                    return Ok(Some((standing, false)));
                };
                let refusal = native_start::refusal(&self.dir(sha), &build.executable_sha256)?;
                let crashed_early = refusal == Some(native_start::CRASHED_ONCE);
                let standing = match refusal {
                    Some(native_start::CRASHED_TWICE) => {
                        Standing::Failed(native_start::CRASHED_TWICE.to_owned())
                    }
                    _ => standing,
                };
                Ok(Some((standing, crashed_early)))
            })();
            if let Ok(Some(result)) = checked {
                return result;
            }
        }
        (standing, false)
    }

    /// [`Self::start`] for a ROM file.
    fn start_rom(&self, rom: &Path, installed: Option<&str>, current_exe: Option<&Path>) -> Start {
        let Ok(sha) = rom_sha256(rom) else {
            // The launcher could still read it if this is a native start.
            if let Some(installed) = installed {
                native_start::begin(&self.dir(installed));
            }
            return Start::AsIs;
        };
        self.start(&sha, installed, current_exe)
    }

    /// How a process running `current_exe`, with native code for `installed`,
    /// should play `sha`.
    ///
    /// It never becomes the running executable: that does not carry `sha`, so
    /// starting it again would repeat forever. Such an entry is misfiled and is
    /// dropped.
    fn start(&self, sha: &str, installed: Option<&str>, current_exe: Option<&Path>) -> Start {
        let hold = || {
            self.hold_for_launch(sha).unwrap_or_else(|error| {
                eprintln!("[fn64-shell] using the dynamic engine: {error}");
                Err(NotNative::Unknown(error.to_string()))
            })
        };
        if installed == Some(sha) {
            #[cfg(unix)]
            {
                let launched = native_start::begin(&self.dir(sha));
                let cached = current_exe.is_some_and(|exe| same_file(exe, &self.executable(sha)));
                if launched || !cached {
                    return Start::AsIs;
                }
                // No launcher chose this start: the game restarted itself. What
                // rules a build out, the player's choice included, counts here too.
                return match hold() {
                    Ok(launch) => {
                        launch.begin_here(&self.dir(sha));
                        Start::AsIs
                    }
                    Err(why) => Start::Dynamic(why),
                };
            }
            #[cfg(not(unix))]
            {
                let cached = current_exe.is_some_and(|exe| same_file(exe, &self.executable(sha)));
                if !cached {
                    return Start::AsIs;
                }
                return match hold() {
                    Ok(_launch) => Start::AsIs,
                    Err(why) => Start::Dynamic(why),
                };
            }
        }
        // An unknown executable could be the game itself.
        let Some(current_exe) = current_exe else {
            let why = "fn64 cannot find its own executable".to_owned();
            return Start::Dynamic(NotNative::Unknown(why));
        };
        let launch = match hold() {
            Ok(launch) => launch,
            Err(why) => return Start::Dynamic(why),
        };
        let game = &launch.game;
        if !same_file(current_exe, game) {
            return Start::Become(launch);
        }
        launch.give_up();
        eprintln!(
            "[fn64-shell] native build {} carries code for {}, not this ROM; \
             discarding it and using the dynamic engine",
            game.display(),
            installed.unwrap_or("no ROM")
        );
        if let Err(error) = std::fs::remove_file(self.receipt(sha)) {
            eprintln!("[fn64-shell] cannot discard it: {error}");
            // A build would find it there and come back to the same game.
            return Start::Dynamic(NotNative::Unknown(error.to_string()));
        }
        Start::Dynamic(NotNative::NoBuild)
    }
}

/// How this process plays a ROM.
pub enum Start {
    /// As the native game it is to become.
    Become(Launch),
    /// With any native code it carries for this ROM.
    AsIs,
    /// Without native code, even if it carries some.
    Dynamic(NotNative),
}

/// Why a start is not the native game.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotNative {
    /// This engine has no build that passed its trial, or one that is ruled out.
    NoBuild,
    /// The player chose Instant Play for the build that is there.
    Declined,
    /// It crashed early last time: see [`crate::native_start`].
    #[cfg_attr(not(unix), allow(dead_code))]
    CrashedEarly,
    /// Its build could not be looked at.
    Unknown(String),
}

/// A native game about to be started.
pub struct Launch {
    pub game: PathBuf,
    #[cfg(unix)]
    marker: Marker,
    /// See [`Cache::commit`].
    _lock: File,
}

impl Launch {
    /// It was not started after all.
    pub fn give_up(&self) {
        #[cfg(unix)]
        if let Err(error) = self.marker.give_up() {
            eprintln!("[fn64-shell] cannot forget a native start: {error}");
        }
    }

    /// This process is that game already. The marker's lock is held until it
    /// ends, by the open file nobody closes.
    #[cfg(unix)]
    fn begin_here(self, game: &Path) {
        std::mem::forget(self.marker);
        native_start::begin(game);
    }
}

pub(crate) fn native_executable_name(stem: &str) -> String {
    format!("{stem}{}", std::env::consts::EXE_SUFFIX)
}

pub(crate) fn staged_receipt(built: &Path) -> PathBuf {
    built.with_extension("json")
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const WINDOWS_RENAME_MAX_ATTEMPTS: usize = 8;
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const WINDOWS_RENAME_BASE_DELAY: Duration = Duration::from_millis(25);
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const WINDOWS_RENAME_MAX_DELAY: Duration = Duration::from_millis(500);
#[cfg_attr(not(windows), allow(dead_code))]
const WINDOWS_ERROR_ACCESS_DENIED: i32 = 5;
#[cfg_attr(not(windows), allow(dead_code))]
const WINDOWS_ERROR_SHARING_VIOLATION: i32 = 32;

/// Whether `error` indicates a transient Windows Defender / real-time scanner
/// lock during `.exe` or directory publication (`ERROR_ACCESS_DENIED` = 5,
/// `ERROR_SHARING_VIOLATION` = 32, or `ErrorKind::PermissionDenied`).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn is_windows_transient_rename_error(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::PermissionDenied
        || matches!(
            error.raw_os_error(),
            Some(WINDOWS_ERROR_ACCESS_DENIED | WINDOWS_ERROR_SHARING_VIOLATION)
        )
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_rename_backoff_delay(
    retry_index: usize,
    base_delay: Duration,
    max_delay: Duration,
) -> Duration {
    let shift = retry_index.min(16) as u32;
    let multiplier = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
    base_delay.saturating_mul(multiplier).min(max_delay)
}

/// Run `op` with bounded exponential backoff while it fails with a transient
/// Windows Defender sharing/access error. Non-transient errors return
/// immediately with zero retries; exhausted attempts return the last error.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn retry_transient_rename_with<Op, Sleep>(
    max_attempts: usize,
    base_delay: Duration,
    max_delay: Duration,
    mut op: Op,
    mut sleep: Sleep,
) -> std::io::Result<()>
where
    Op: FnMut() -> std::io::Result<()>,
    Sleep: FnMut(Duration),
{
    let attempts = max_attempts.max(1);
    for attempt in 0..attempts {
        match op() {
            Ok(()) => return Ok(()),
            Err(error)
                if attempt + 1 < attempts && is_windows_transient_rename_error(&error) =>
            {
                sleep(windows_rename_backoff_delay(attempt, base_delay, max_delay));
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("retry loop always returns on the final attempt")
}

/// Rename `src` to `dst`, retrying transient Windows Defender scanner locks
/// (`ERROR_ACCESS_DENIED` / `ERROR_SHARING_VIOLATION`) with bounded exponential
/// backoff on Windows. On non-Windows hosts this calls `std::fs::rename` once.
pub(crate) fn rename_with_windows_retry(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        retry_transient_rename_with(
            WINDOWS_RENAME_MAX_ATTEMPTS,
            WINDOWS_RENAME_BASE_DELAY,
            WINDOWS_RENAME_MAX_DELAY,
            || std::fs::rename(src, dst),
            std::thread::sleep,
        )
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(src, dst)
    }
}

/// Replace `dst` with `src`. On Unix `rename` replaces atomically; on Windows
/// an existing read-only or running `.exe` target may reject in-place
/// overwrite (moved aside to `.old.<pid>`), and Windows Defender real-time
/// scanning may transiently hold `src` or `dst` with OS error 5 / 32 (retried
/// with bounded exponential backoff).
pub(crate) fn replace_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        replace_file_with(
            src,
            dst,
            |from, to| std::fs::rename(from, to),
            exists,
            remove_if_there,
            std::thread::sleep,
        )
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(src, dst)
    }
}

#[cfg(any(windows, test))]
fn replace_file_with<Rename, Exists, Remove, Sleep>(
    src: &Path,
    dst: &Path,
    mut rename_fn: Rename,
    mut exists_fn: Exists,
    mut remove_fn: Remove,
    mut sleep_fn: Sleep,
) -> std::io::Result<()>
where
    Rename: FnMut(&Path, &Path) -> std::io::Result<()>,
    Exists: FnMut(&Path) -> std::io::Result<bool>,
    Remove: FnMut(&Path) -> std::io::Result<()>,
    Sleep: FnMut(Duration),
{
    match rename_fn(src, dst) {
        Ok(()) => Ok(()),
        Err(error)
            if (error.kind() == std::io::ErrorKind::AlreadyExists
                || is_windows_transient_rename_error(&error))
                && exists_fn(dst)? =>
        {
            let aside = old_replaced_path(dst);
            let _ = remove_fn(&aside);
            retry_transient_rename_with(
                WINDOWS_RENAME_MAX_ATTEMPTS,
                WINDOWS_RENAME_BASE_DELAY,
                WINDOWS_RENAME_MAX_DELAY,
                || rename_fn(dst, &aside),
                &mut sleep_fn,
            )?;
            match retry_transient_rename_with(
                WINDOWS_RENAME_MAX_ATTEMPTS,
                WINDOWS_RENAME_BASE_DELAY,
                WINDOWS_RENAME_MAX_DELAY,
                || rename_fn(src, dst),
                &mut sleep_fn,
            ) {
                Ok(()) => {
                    let _ = remove_fn(&aside);
                    Ok(())
                }
                Err(commit_err) => {
                    if let Err(restore_err) = retry_transient_rename_with(
                        WINDOWS_RENAME_MAX_ATTEMPTS,
                        WINDOWS_RENAME_BASE_DELAY,
                        WINDOWS_RENAME_MAX_DELAY,
                        || rename_fn(&aside, dst),
                        &mut sleep_fn,
                    ) {
                        return Err(std::io::Error::new(
                            commit_err.kind(),
                            format!(
                                "failed to commit {} to {} ({commit_err}); \
                                 rollback restore from {} also failed ({restore_err}); \
                                 previous backup preserved at {}",
                                src.display(),
                                dst.display(),
                                aside.display(),
                                aside.display()
                            ),
                        ));
                    }
                    Err(commit_err)
                }
            }
        }
        Err(error) if is_windows_transient_rename_error(&error) => {
            // `dst` is absent (first native `.exe` publish): retry transient
            // Defender scanner locks on `src` up to `WINDOWS_RENAME_MAX_ATTEMPTS`.
            let mut retry_idx = 0usize;
            let mut last_err = error;
            while retry_idx + 1 < WINDOWS_RENAME_MAX_ATTEMPTS {
                sleep_fn(windows_rename_backoff_delay(
                    retry_idx,
                    WINDOWS_RENAME_BASE_DELAY,
                    WINDOWS_RENAME_MAX_DELAY,
                ));
                match rename_fn(src, dst) {
                    Ok(()) => return Ok(()),
                    Err(next_err) if is_windows_transient_rename_error(&next_err) => {
                        last_err = next_err;
                        retry_idx += 1;
                    }
                    Err(next_err) => return Err(next_err),
                }
            }
            Err(last_err)
        }
        Err(error) => Err(error),
    }
}

#[cfg(any(windows, test))]
fn old_replaced_path(dst: &Path) -> PathBuf {
    let mut name = dst.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".old.{}", std::process::id()));
    dst.with_file_name(name)
}

fn remove_replaced_backups(game: &Path) -> std::io::Result<()> {
    for child in std::fs::read_dir(game)? {
        let child = child?;
        if child.file_type()?.is_dir() {
            continue;
        }
        let name = child.file_name();
        if name.to_string_lossy().contains(".old.") {
            // On Windows, a still-running older `.exe` cannot be unlinked until
            // it exits; leave it for the next sweep.
            let _ = remove_if_there(&child.path());
        }
    }
    Ok(())
}

fn is_sha256(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn remove_stagings(game: &Path) -> std::io::Result<()> {
    remove_children(game, |name, _| {
        name.to_str().is_some_and(|name| {
            name.starts_with(STAGING_PREFIX) || name.starts_with(LEGACY_STAGING_PREFIX)
        })
    })
}

/// Remove the entries of `folder` that `unwanted` accepts, told each one's name
/// and whether it is a folder. A link is removed, never what it leads to.
/// `folder` itself must be [`Cache::own`].
pub fn remove_children(
    folder: &Path,
    unwanted: impl Fn(&std::ffi::OsStr, bool) -> bool,
) -> std::io::Result<()> {
    for child in std::fs::read_dir(folder)? {
        let child = child?;
        let is_dir = child.file_type()?.is_dir();
        if !unwanted(&child.file_name(), is_dir) {
            continue;
        }
        if is_dir {
            std::fs::remove_dir_all(child.path())?;
        } else {
            std::fs::remove_file(child.path())?;
        }
    }
    Ok(())
}

/// Whether anything, even a broken link, is at `path`.
pub fn exists(path: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

pub fn remove_if_there(file: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(file) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// An empty file at `path` in place of what was there. Opening the old one
/// would write through a link.
pub fn new_file(path: &Path) -> std::io::Result<File> {
    remove_if_there(path)?;
    File::options().write(true).create_new(true).open(path)
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// The compiler for this app's revision.
fn open_engine(paths: &ProfilePaths) -> Result<Engine, String> {
    match engine_revision() {
        Some(revision) => Engine::open(&paths.aot_engine_dir(), revision),
        None => Err(format!("this build has no native engine: {INSTALL_REMEDY}")),
    }
}

/// Why this app cannot compile games, if so.
pub fn check_engine(paths: &ProfilePaths) -> Result<(), String> {
    open_engine(paths).map(drop)
}

/// A verified, host-independent cold Static AOT runner (`--overlays native`,
/// `--profile play-native`, no `CapturePolicy`, no machine-local `PlayObserved`
/// plan) eligible for online room negotiation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColdAotBuild {
    pub executable: PathBuf,
    /// Deterministic key over the cold-AOT build inputs (`rom_sha256`,
    /// `timing_revision`, `engine_revision`, `profile`, `overlays`).
    /// Rooms negotiate cold Static AOT only when every participating player
    /// reports the same key; strict `ProgramArtifactIdentity` admission still
    /// verifies identical generated code before poll 0.
    pub key: [u8; 32],
}

fn compute_cold_aot_key(sha: &str, identity: &Identity) -> [u8; 32] {
    let mut hasher = Sha256::new();
    update_len_prefixed_sha256(&mut hasher, b"fn64.cold-aot-room-key.v1");
    update_len_prefixed_sha256(&mut hasher, sha.as_bytes());
    update_len_prefixed_sha256(&mut hasher, identity.timing_revision.as_bytes());
    update_len_prefixed_sha256(&mut hasher, identity.engine_revision.as_bytes());
    update_len_prefixed_sha256(&mut hasher, identity.profile.as_bytes());
    update_len_prefixed_sha256(&mut hasher, identity.overlays.as_bytes());
    hasher.finalize().into()
}

/// Inspect whether `paths` has an intact, trial-passed, non-crashed, non-declined
/// cold Static AOT build (without machine-local `PlayObserved` pages) for `rom_sha256`.
pub fn cold_aot_build(paths: &ProfilePaths, rom_sha256: &str) -> Option<ColdAotBuild> {
    let revision = engine_revision()?;
    Cache::new(paths.aot_cache_dir(), revision).cold_aot_build(rom_sha256)
}

/// How this process should play `target` (base ROM, soft-patched ROM, or
/// approved mod profile), keyed by the post-patch effective normalized ROM
/// SHA-256 in `aot-cache/<effective-sha>/`.
pub fn choose_start_target(
    paths: &ProfilePaths,
    target: &EffectiveRomSource,
    verified_base_sha: Option<&str>,
) -> Start {
    let Some(revision) = engine_revision() else {
        return Start::AsIs;
    };
    let cache = Cache::new(paths.aot_cache_dir(), revision);
    let installed = crate::native_program::installed();
    let exe = std::env::current_exe().ok();
    match target {
        EffectiveRomSource::BaseRom(rom) => match verified_base_sha {
            Some(sha) => cache.start(sha, installed.as_deref(), exe.as_deref()),
            None => cache.start_rom(rom, installed.as_deref(), exe.as_deref()),
        },
        EffectiveRomSource::SoftPatch { .. } | EffectiveRomSource::ModProfile { .. } => {
            let Ok(image) = RomImage::read_target(target, paths) else {
                return Start::AsIs;
            };
            cache.start(&image.sha256, installed.as_deref(), exe.as_deref())
        }
    }
}

/// Where one ROM stands on its way to native code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    /// Playable now on the dynamic engine; no native build yet.
    InstantReady,
    Queued,
    Discovering,
    Compiling,
    Linking,
    /// Built but never tried, and nothing is about to.
    Untried,
    /// Built. Its trial waits until nothing is being played.
    TrialQueued,
    Trying,
    Ready,
    /// Ready, but the player chose Instant Play.
    Declined,
    Failed(String),
}

impl Phase {
    fn waiting_for(work: Work) -> Self {
        match work {
            Work::Build => Self::Queued,
            Work::Trial => Self::TrialQueued,
        }
    }

    /// With `work` still to do, and nobody about to do it.
    fn without(work: Work) -> Self {
        match work {
            Work::Build => Self::InstantReady,
            Work::Trial => Self::Untried,
        }
    }

    /// Whether a restart would play the native version, if the player chose it.
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready | Self::Declined)
    }

    pub fn to_ui(&self) -> fn64_ui::couch::NativeStatus<'_> {
        use fn64_ui::couch::NativeStatus;
        match self {
            Self::InstantReady => NativeStatus::InstantReady,
            Self::Queued => NativeStatus::Queued,
            Self::Discovering => NativeStatus::Discovering,
            Self::Compiling => NativeStatus::Compiling,
            Self::Linking => NativeStatus::Linking,
            Self::Untried => NativeStatus::Untried,
            Self::TrialQueued => NativeStatus::TrialQueued,
            Self::Trying => NativeStatus::Trying,
            Self::Ready => NativeStatus::Ready,
            Self::Declined => NativeStatus::Declined,
            Self::Failed(reason) => NativeStatus::Failed { reason },
        }
    }
}

impl From<&Standing> for Phase {
    fn from(standing: &Standing) -> Self {
        match standing {
            Standing::Missing | Standing::Stale => Self::InstantReady,
            Standing::Untried => Self::Untried,
            Standing::Current | Standing::RefreshObserved | Standing::RefreshUntried => Self::Ready,
            Standing::Declined => Self::Declined,
            Standing::Failed(reason) => Self::Failed(reason.clone()),
        }
    }
}

fn is_refresh_standing(standing: &Standing) -> bool {
    matches!(
        standing,
        Standing::RefreshObserved | Standing::RefreshUntried
    )
}

pub(super) fn engine_revision_use_lock_path(engine_root: &Path, revision: &str) -> PathBuf {
    engine_root.join(format!(".{revision}.use.lock"))
}

fn acquire_engine_use_lock(engine_dir: &Path, revision: &str) -> Option<Arc<File>> {
    let parent = engine_dir.parent()?;
    if engine_dir.file_name().and_then(|n| n.to_str()) != Some(revision) {
        return None;
    }
    let lock_path = engine_revision_use_lock_path(parent, revision);
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
        .ok()?;
    file.lock_shared().ok()?;
    Some(Arc::new(file))
}

#[derive(Clone)]
struct Engine {
    dir: PathBuf,
    discover_bin: PathBuf,
    shell_jsonl: PathBuf,
    #[allow(dead_code)] // Validated by v2 manifest for Layer 1 rlib pack layout.
    rlib_dir: PathBuf,
    toolchain_bin: PathBuf,
    free_space_floor: u64,
    free_space: fn(&Path) -> std::io::Result<u64>,
    trial_patience: Duration,
    /// Shared advisory lock on `<aot-engine>/.<revision>.use.lock` held while
    /// this process uses `dir`, preventing peer instances from pruning an
    /// active revision.
    _in_use_lock: Option<Arc<File>>,
}

impl Engine {
    fn open(root: &Path, revision: &str) -> Result<Self, String> {
        Self::open_dir(root.join(revision), revision)
    }

    fn open_dir(dir: PathBuf, revision: &str) -> Result<Self, String> {
        let in_use_lock = acquire_engine_use_lock(&dir, revision);
        let resolved = ResolvedEngineManifest::load(&dir, revision)?;
        Ok(Self {
            dir,
            discover_bin: resolved.discover_bin,
            shell_jsonl: resolved.shell_jsonl,
            rlib_dir: resolved.rlib_dir,
            toolchain_bin: resolved.toolchain_bin,
            free_space_floor: FREE_SPACE_FLOOR,
            free_space,
            trial_patience: TRIAL_PATIENCE,
            _in_use_lock: in_use_lock,
        })
    }

    #[cfg(test)]
    fn open_dir_with_probe(
        dir: PathBuf,
        revision: &str,
        probe: &dyn setup_plan::EnvProbe,
    ) -> Result<Self, String> {
        let in_use_lock = acquire_engine_use_lock(&dir, revision);
        let resolved = ResolvedEngineManifest::load_with_probe(&dir, revision, probe)?;
        Ok(Self {
            dir,
            discover_bin: resolved.discover_bin,
            shell_jsonl: resolved.shell_jsonl,
            rlib_dir: resolved.rlib_dir,
            toolchain_bin: resolved.toolchain_bin,
            free_space_floor: FREE_SPACE_FLOOR,
            free_space,
            trial_patience: TRIAL_PATIENCE,
            _in_use_lock: in_use_lock,
        })
    }

    fn check_space(&self, game: &Path) -> Result<(), String> {
        match (self.free_space)(game) {
            Ok(free) if free < self.free_space_floor => Err(format!(
                "this disk has less than {} GB free",
                self.free_space_floor.div_ceil(1_000_000_000)
            )),
            Ok(_) => Ok(()),
            Err(error) => Err(io("cannot tell how much disk space is free")(error)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn command(
        &self,
        build: &Identity,
        rom: &Path,
        out: &Path,
        scratch: &Path,
        observed_store: Option<&Path>,
        jobs: usize,
        pace: Pace,
        foreground: bool,
    ) -> Command {
        let command = command_with_pace(&self.discover_bin, pace, foreground);
        self.configure(command, build, rom, out, scratch, observed_store, jobs)
    }

    #[allow(clippy::too_many_arguments)]
    fn configure(
        &self,
        mut command: Command,
        build: &Identity,
        rom: &Path,
        out: &Path,
        scratch: &Path,
        observed_store: Option<&Path>,
        jobs: usize,
    ) -> Command {
        command
            .args(["build-aot-probe", "--host", "shell", "--progress"])
            .args(["--overlays", &build.overlays, "--profile", &build.profile])
            .arg("--rom")
            .arg(rom)
            .arg("--probe-artifacts")
            .arg(&self.shell_jsonl)
            .arg("--out")
            .arg(out)
            .current_dir(&self.dir)
            .env("TMPDIR", scratch)
            .env("FN64_RECOMPILE_JOBS", jobs.to_string())
            .env_remove("FN64_BOOT_CAPTURE_RECEIPT");
        #[cfg(windows)]
        command.env("TEMP", scratch).env("TMP", scratch);
        if let Some(store) = observed_store.filter(|_| build.overlays == "native") {
            command.arg("--observed-store").arg(store);
        }
        let rustc_exe = self.toolchain_bin.join(native_executable_name("rustc"));
        command.env("RUSTC", &rustc_exe);
        let mut path = vec![self.toolchain_bin.clone()];
        if let Some(existing) = std::env::var_os("PATH") {
            path.extend(std::env::split_paths(&existing));
        } else {
            #[cfg(not(windows))]
            path.extend(std::env::split_paths("/usr/bin:/bin"));
        }
        if let Ok(path) = std::env::join_paths(path) {
            command.env("PATH", path);
        }
        command
    }
}

fn command_with_pace(program: &Path, pace: Pace, foreground: bool) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const NORMAL_PRIORITY_CLASS: u32 = 0x0000_0020;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        const IDLE_PRIORITY_CLASS: u32 = 0x0000_0040;
        let priority = match pace {
            Pace::Full if foreground => NORMAL_PRIORITY_CLASS,
            Pace::Full => BELOW_NORMAL_PRIORITY_CLASS,
            Pace::Background => IDLE_PRIORITY_CLASS,
        };
        let mut command = Command::new(program);
        command.creation_flags(CREATE_NO_WINDOW | priority);
        command
    }
    #[cfg(not(windows))]
    {
        if pace == Pace::Full && foreground {
            return Command::new(program);
        }
        // Both apply to everything the builder starts.
        let (launcher, yielding): (_, &[&str]) = match pace {
            Pace::Full => ("/usr/bin/nice", &["-n", "10"]),
            // Efficiency cores and throttled disk access.
            Pace::Background if cfg!(target_os = "macos") => ("/usr/sbin/taskpolicy", &["-b"]),
            Pace::Background => ("/usr/bin/nice", &["-n", "19"]),
        };
        let mut command = Command::new(launcher);
        command.args(yielding).arg(program);
        command
    }
}

#[cfg(not(windows))]
struct BuildLeash(crate::aot_guard::Leash);

#[cfg(not(windows))]
impl BuildLeash {
    fn kill(&mut self) -> bool {
        self.0.kill()
    }
}

#[cfg(windows)]
struct BuildLeash {
    pid: u32,
    disarmed: bool,
}

#[cfg(windows)]
impl BuildLeash {
    fn new(pid: u32) -> Self {
        Self {
            pid,
            disarmed: false,
        }
    }

    fn kill(&mut self) -> bool {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        Command::new("taskkill")
            .args(["/PID", &self.pid.to_string(), "/T", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

#[cfg(windows)]
impl Drop for BuildLeash {
    fn drop(&mut self) {
        if !self.disarmed {
            let _ = self.kill();
        }
    }
}

/// How many games compile at once for `cores` logical CPUs and `concurrency`:
/// `Auto` runs `2` concurrent builds on `>= 8` cores and `1` on `< 8` cores;
/// explicit `1` or `2` overrides it.
fn worker_count(cores: usize, concurrency: BuildConcurrency) -> usize {
    concurrency.resolved_slots(cores)
}

/// Derive a user-facing Build Queue stage and honest stage-banded progress
/// percentage (`0..=100`) from the active build phase and time spent in stage.
fn stage_and_progress(phase: &Phase, work: Work, stage_elapsed: Duration) -> (BuildQueueStage, u8) {
    let secs = stage_elapsed.as_secs();
    match phase {
        Phase::Discovering => (BuildQueueStage::Discovering, 10 + secs.min(14) as u8),
        Phase::Compiling => (
            BuildQueueStage::Compiling,
            28 + ((secs.saturating_mul(46)) / 90).min(46) as u8,
        ),
        Phase::Linking => (BuildQueueStage::Linking, 78 + secs.min(11) as u8),
        Phase::Trying => (
            BuildQueueStage::Verifying,
            91 + ((secs.saturating_mul(7)) / 15).min(7) as u8,
        ),
        Phase::Ready => (BuildQueueStage::Verifying, 100),
        _ => (
            if work == Work::Trial {
                BuildQueueStage::Verifying
            } else {
                BuildQueueStage::Discovering
            },
            10,
        ),
    }
}

/// Sum file bytes under `root` without following symlinks and without ever
/// deleting or modifying private native builds.
pub fn dir_size_no_symlinks(root: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(root) else {
        return 0;
    };
    if meta.file_type().is_symlink() {
        return 0;
    }
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

/// Measure total bytes on disk and cached game count under `aot-cache`.
/// Never follows symlinks and never deletes private builds.
pub fn cache_footprint_bytes(cache_root: &Path) -> (u64, usize) {
    let Ok(meta) = std::fs::symlink_metadata(cache_root) else {
        return (0, 0);
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return (0, 0);
    }
    let mut total = 0u64;
    let mut entries = 0usize;
    let Ok(read_dir) = std::fs::read_dir(cache_root) else {
        return (0, 0);
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        let Ok(entry_meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if entry_meta.file_type().is_symlink() {
            continue;
        }
        if entry_meta.is_dir() {
            let is_game_dir = entry
                .file_name()
                .to_str()
                .is_some_and(is_sha256);
            if is_game_dir {
                entries += 1;
            }
            total = total.saturating_add(dir_size_no_symlinks(&path));
        } else if entry_meta.is_file() {
            total = total.saturating_add(entry_meta.len());
        }
    }
    (total, entries)
}

/// Summary of the out-of-sight native build trial (`trial.json`) for one game.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum TrialSummary {
    #[default]
    NotTested,
    Passed {
        fields: u32,
        flat: bool,
    },
    Undecided {
        attempts: u32,
        max_attempts: u32,
    },
    Refused {
        reason: String,
        attempts: u32,
    },
}

/// Local native compiler and engine readiness status for the Native Build Center.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineReadiness {
    pub revision: Option<String>,
    pub available: bool,
    pub toolchain_present: bool,
    pub free_space_bytes: Option<u64>,
    pub free_space_floor_bytes: u64,
    pub requirement_note: String,
}

/// One queued or running job in the Native Build Center.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueEntry {
    pub path: PathBuf,
    pub work: Work,
    pub reason: Reason,
    pub running: bool,
    pub pace: Option<Pace>,
    pub elapsed: Option<Duration>,
}

/// Per-game build, trial, failure, timing, and cache footprint metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct GameBuildReport {
    pub path: PathBuf,
    pub phase: Phase,
    pub trial: TrialSummary,
    pub failure_reason: Option<String>,
    /// Recorded compile duration for the cached native build (time to native
    /// readiness, distinct from time to input).
    pub build_secs: Option<f64>,
    /// Live elapsed time if this game is currently compiling or being trialed.
    pub active_elapsed: Option<Duration>,
    /// Bytes on disk in `aot-cache/<sha>/`.
    pub cache_bytes: u64,
    pub crashed_early: bool,
}

/// One actively running build or trial in [`BuildQueueSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveBuildItem {
    pub target: EffectiveRomSource,
    pub path: PathBuf,
    pub phase: Phase,
    pub stage: BuildQueueStage,
    pub work: Work,
    pub reason: Reason,
    pub pace: Pace,
    pub elapsed: Duration,
    /// Stage + elapsed progress percentage in `0..=100`.
    pub progress_percent: u8,
    /// Compiler worker jobs (`FN64_RECOMPILE_JOBS`) granted to this slot.
    pub compiler_jobs: usize,
}

/// One waiting build or trial in [`BuildQueueSnapshot`], in exact execution order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitingBuildItem {
    pub target: EffectiveRomSource,
    pub path: PathBuf,
    pub phase: Phase,
    pub work: Work,
    pub reason: Reason,
    /// 1-based position in the waiting queue.
    pub position: usize,
    /// False for foreground Launch items pinned at top priority.
    pub can_reorder: bool,
}

/// Ordered top-down snapshot of active builds, waiting jobs in exact execution
/// order, active concurrency setting, and CPU core budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildQueueSnapshot {
    pub active: Vec<ActiveBuildItem>,
    pub waiting: Vec<WaitingBuildItem>,
    pub concurrency: BuildConcurrency,
    pub effective_slots: usize,
    pub logical_cores: usize,
    pub total_core_budget: usize,
    pub per_slot_core_budget: usize,
}

/// Snapshot of the Native Build Center produced without blocking UI I/O.
#[derive(Debug, Clone, PartialEq)]
pub struct BuildCenterReport {
    pub automatic: Option<bool>,
    pub play_while_building: Option<bool>,
    pub concurrency: BuildConcurrency,
    pub effective_slots: usize,
    pub total_core_budget: usize,
    pub per_slot_core_budget: usize,
    pub beside_game: BesideGame,
    pub profile_play: Play,
    pub engine: EngineReadiness,
    pub cache_total_bytes: u64,
    pub cache_entry_count: usize,
    pub queue: Vec<QueueEntry>,
    pub games: Vec<GameBuildReport>,
}

#[derive(Debug, Clone, Default)]
struct GameCacheMeta {
    trial: TrialSummary,
    build_secs: Option<f64>,
    failure_reason: Option<String>,
    cache_bytes: u64,
}

/// A game on the player's shelf, most recently played first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shelved {
    pub path: PathBuf,
    pub source: Source,
}

/// A trial has to say something before this runs out.
struct Patience {
    until: Instant,
    over: bool,
}

struct Running {
    build: Build<EffectiveRomSource>,
    started_at: Instant,
    stage_started_at: Instant,
    /// Live execution stage of this active job, tracked independently of the
    /// shelf's launch-readiness `state.phases` so background refresh builds on
    /// an already-`Ready` game still display Discovering/Compiling/Linking/Verifying.
    live_phase: Phase,
    compiler_jobs: usize,
    /// Whether this active subprocess was spawned with foreground Launch
    /// priority and core budget.
    foreground_process: bool,
    patience: Option<Patience>,
    /// The builder's processes, while there are any.
    leash: Option<BuildLeash>,
    /// [`BUILD_LOCK`], once it is this build's turn.
    lock: Option<File>,
    #[cfg(windows)]
    stop_marker: Option<PathBuf>,
    /// Being killed; its thread has yet to notice. The game may already wait
    /// for its next turn.
    cancelled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueMove {
    Top,
    Up,
    Down,
}

#[derive(Default)]
struct State {
    phases: HashMap<EffectiveRomSource, Phase>,
    standings: HashMap<EffectiveRomSource, Standing>,
    meta: HashMap<EffectiveRomSource, GameCacheMeta>,
    /// Ready native builds whose last launch crashed early once, so the next
    /// launch will fall back to Dynamic (`NotNative::CrashedEarly`).
    early_crashes: HashSet<EffectiveRomSource>,
    shelf: Vec<Shelved>,
    /// Optional non-shelf active target (e.g. soft-patched or mod-profiled
    /// session) included in automatic replanning without adding it to the shelf.
    active_target: Option<EffectiveRomSource>,
    waiting: Vec<Job<EffectiveRomSource>>,
    /// Automatic waiting targets whose queue order was explicitly set by the
    /// user so `replan()` preserves their chosen top-down order.
    manual_waiting_order: HashSet<EffectiveRomSource>,
    running: Vec<Running>,
    /// Requests so far, which orders them.
    requests: u64,
    /// Monotonic counter placing background pre-warms behind explicit shelf items.
    prewarm_seq: u64,
    /// Targets whose background pre-warm was cancelled while an async scan was
    /// still hashing the ROM on disk; cleared by a fresh `prewarm_target`.
    cancelled_prewarms: HashSet<EffectiveRomSource>,
    /// Targets suppressed from automatic `replan()` / background pre-warm
    /// re-enqueue after `cancel_all()` or individual `stop_target()`. Cleared
    /// only on an explicit user build request or deliberate fresh pre-warm.
    auto_suppressed: HashSet<EffectiveRomSource>,
    /// Monotonic counter incremented on every `cancel_all()` so in-flight shelf
    /// and pre-warm scans detect cancellation that arrived while hashing off-lock.
    cancel_all_epoch: u64,
    /// Per-target `cancel_all_epoch` recorded on explicit reimport (`prewarm`)
    /// or user build request (`request`/`resume`/`launch`). A late stale shelf
    /// or pre-warm scan whose captured epoch is strictly older than this target's
    /// fresh intent at the current `cancel_all_epoch` never reinserts
    /// `auto_suppressed`, even if the fresh build already finished to `Ready`.
    /// Pruned whenever targets leave the shelf or a newer `cancel_all()` runs.
    fresh_intent_epoch: HashMap<EffectiveRomSource, u64>,
    /// Bounded FIFO of unknown ROM targets awaiting a background pre-warm scan.
    prewarm_scan_queue: VecDeque<EffectiveRomSource>,
    /// O(1) deduplication set mirroring `prewarm_scan_queue`.
    prewarm_scan_queued: HashSet<EffectiveRomSource>,
    /// Targets currently being hashed off-lock by a pre-warm scan worker,
    /// mapped to the latest `cancel_all_epoch` intent for that target.
    /// Kept owned until scan completion under the state lock so overlapping
    /// `prewarm_batch` calls cannot schedule a duplicate scan, while a fresh
    /// explicit reimport after `cancel_all()` updates the target's epoch so the
    /// completing scan admits the fresh build instead of reinstating suppression.
    prewarm_scan_in_flight: HashMap<EffectiveRomSource, u64>,
    /// Active background pre-warm scan worker threads (<= MAX_PREWARM_SCAN_WORKERS).
    prewarm_scan_workers: usize,
    /// The player's switch, as last read.
    automatic: bool,
    /// Persistent opt-in play-now preference (`[native] play-while-building`).
    play_while_building: bool,
    /// Bounded concurrent build slots preference (`[native] concurrency`).
    concurrency: BuildConcurrency,
    /// Last measured disk usage under `aot-cache` (updated off the UI thread).
    cache_total_bytes: u64,
    cache_entry_count: usize,
    free_space_bytes: Option<u64>,
    /// What this process plays, or runs as a child.
    play: Play,
    /// Tells the other windows of a match run from this one.
    match_lease: Option<Lease>,
    /// The most demanding play on the profile, as last read.
    profile_play: Play,
    /// Threads still finding out where games stand.
    scans: usize,
    /// Threads still carrying a Stop to the other windows.
    stops: usize,
    watching: bool,
    swept: bool,
    /// This process ends for good as soon as a build has to give way.
    finishing: bool,
    closing: bool,
}

impl State {
    /// The build of `target` that is not being cancelled.
    fn live(&mut self, target: &EffectiveRomSource) -> Option<&mut Running> {
        self.running
            .iter_mut()
            .find(|running| !running.cancelled && &running.build.job.key == target)
    }

    /// Kill the build of `target`, if there is one, and return its job.
    fn kill(&mut self, target: &EffectiveRomSource) -> Option<Job<EffectiveRomSource>> {
        let running = self.live(target)?;
        running.cancelled = true;
        if let Some(leash) = &mut running.leash {
            leash.kill();
        }
        Some(running.build.job.clone())
    }

    /// Forget that `target` waits, or kill what runs for it.
    fn cancel(&mut self, target: &EffectiveRomSource) {
        let running = self.kill(target);
        let waiting = self.waiting.iter().find(|job| &job.key == target);
        let work = running.as_ref().or(waiting).map(|job| job.work);
        self.waiting.retain(|job| &job.key != target);
        self.manual_waiting_order.remove(target);
        let phase = if let Some(existing) = self
            .phases
            .get(target)
            .filter(|phase| phase.is_ready())
            .cloned()
        {
            existing
        } else if self.standings.get(target).is_some_and(is_refresh_standing) {
            Phase::Ready
        } else {
            work.map_or(Phase::InstantReady, Phase::without)
        };
        self.phases.insert(target.clone(), phase);
    }

    /// Sort `waiting` into exact top-down execution order (`(reason.rank(), order)`).
    fn normalize_waiting(&mut self) {
        self.waiting
            .sort_by_key(|job| (job.reason.rank(), job.order));
    }

    /// Reorder a non-launch waiting target (`Top`, `Up`, or `Down`) while keeping
    /// `(reason.rank(), order)` aligned 1-to-1 with `waiting` so `aot_policy::decide`
    /// pops jobs in this exact top-down order.
    fn reorder_waiting(&mut self, target: &EffectiveRomSource, op: QueueMove) -> bool {
        self.normalize_waiting();
        let Some(idx) = self.waiting.iter().position(|job| &job.key == target) else {
            return false;
        };
        let floor = self
            .waiting
            .iter()
            .take_while(|job| matches!(job.reason, Reason::Launch { .. }))
            .count();
        if idx < floor {
            return false;
        }
        let new_idx = match op {
            QueueMove::Top => {
                if idx <= floor {
                    return false;
                }
                floor
            }
            QueueMove::Up => {
                if idx <= floor {
                    return false;
                }
                idx - 1
            }
            QueueMove::Down => {
                if idx + 1 >= self.waiting.len() {
                    return false;
                }
                idx + 1
            }
        };
        let job = self.waiting.remove(idx);
        self.waiting.insert(new_idx, job);

        // Enforce non-decreasing reason rank across `waiting[floor..]` so
        // `aot_policy::decide` executes items in this exact top-down order.
        let mut min_rank_after = u8::MAX;
        for job in self.waiting[floor..].iter_mut().rev() {
            let rank = job.reason.rank();
            if rank > min_rank_after {
                job.reason = if min_rank_after <= Reason::Requested.rank() {
                    Reason::Requested
                } else {
                    Reason::Added
                };
            }
            min_rank_after = min_rank_after.min(job.reason.rank());
        }
        for (offset, job) in self.waiting[floor..].iter_mut().enumerate() {
            job.order = offset as u64;
            if job.reason.is_automatic() {
                self.manual_waiting_order.insert(job.key.clone());
            } else {
                self.manual_waiting_order.remove(&job.key);
            }
        }
        let next_order = self.waiting.len() as u64;
        if self.requests < next_order {
            self.requests = next_order;
        }
        true
    }

    /// The player stopped `target`: leave it alone until asked. Suppresses
    /// automatic re-enqueue in `replan()` without discarding a working cached build.
    fn stop(&mut self, target: &EffectiveRomSource) {
        self.cancel(target);
        self.standings.remove(target);
        self.fresh_intent_epoch.remove(target);
        self.auto_suppressed.insert(target.clone());
    }

    /// Whether a stale scan captured at `scan_epoch` has been superseded by an
    /// explicit reimport or user build request recorded at the current
    /// `cancel_all_epoch`, so the stale scan must not reinsert `auto_suppressed`.
    fn has_fresh_intent_after_scan(&self, target: &EffectiveRomSource, scan_epoch: u64) -> bool {
        self.fresh_intent_epoch
            .get(target)
            .copied()
            .is_some_and(|fresh_epoch| {
                fresh_epoch == self.cancel_all_epoch && scan_epoch != fresh_epoch
            })
    }

    /// Bound `fresh_intent_epoch` by retaining only entries from the current
    /// `cancel_all_epoch` whose target is still on the shelf, active, queued,
    /// running, or in pre-warm scanning.
    fn prune_fresh_intent_epochs(&mut self) {
        if self.fresh_intent_epoch.is_empty() {
            return;
        }
        let current_epoch = self.cancel_all_epoch;
        let shelf_paths: HashSet<&Path> = self
            .shelf
            .iter()
            .map(|game| game.path.as_path())
            .collect();
        let active_target = &self.active_target;
        let running = &self.running;
        let waiting = &self.waiting;
        let prewarm_queued = &self.prewarm_scan_queued;
        let prewarm_in_flight = &self.prewarm_scan_in_flight;
        self.fresh_intent_epoch.retain(|target, epoch| {
            if *epoch != current_epoch {
                return false;
            }
            if active_target.as_ref() == Some(target)
                || prewarm_queued.contains(target)
                || prewarm_in_flight.contains_key(target)
                || running
                    .iter()
                    .any(|run| !run.cancelled && &run.build.job.key == target)
                || waiting.iter().any(|job| &job.key == target)
            {
                return true;
            }
            matches!(target, EffectiveRomSource::BaseRom(rom) if shelf_paths.contains(rom.as_path()))
        });
    }

    fn idle(&self) -> bool {
        self.waiting.is_empty() && self.running.is_empty()
    }

    /// Whether a build runs or may be about to. Not if all of them wait for
    /// another window's game.
    fn working(&self) -> bool {
        self.scans > 0 || !self.running.is_empty()
    }
}

/// Why a build ended without a native game.
#[derive(Debug)]
enum Stop {
    /// Cancelled or shut down: unfinished, not failed.
    Interrupted,
    /// By something other than the game, such as a full disk. This process
    /// does not try again unasked, a later one does.
    Failed(String),
    /// The compiler's or trial's verdict on the game, recorded against the
    /// exact `identity` (including `observed_plan_digest`) that was built/tried.
    Rejected {
        reason: String,
        identity: CacheIdentity,
    },
}

impl From<String> for Stop {
    fn from(reason: String) -> Self {
        Self::Failed(reason)
    }
}

/// Upper bound on concurrent background ROM-hashing threads spawned for
/// newly imported or downloaded ROM pre-warms.
const MAX_PREWARM_SCAN_WORKERS: usize = 2;

/// RAII guard ensuring pre-warm scan worker accounting (`prewarm_scan_workers`,
/// `scans`, condvar wakeup, and test active gauge) always cleans up on panic
/// unwind and respawns a replacement worker if queued work remains.
///
/// On normal exit, the worker retires atomically under the same `state` mutex
/// that observed `prewarm_scan_queue` empty and calls `disarm()`, eliminating
/// the lost-worker race between dropping the lock and decrementing the counter.
struct PrewarmScanWorkerGuard {
    shared: Arc<Shared>,
    armed: bool,
}

impl PrewarmScanWorkerGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PrewarmScanWorkerGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        #[cfg(test)]
        self.shared
            .prewarm_scan_active
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        let mut respawn_playing = None;
        {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.prewarm_scan_workers = state.prewarm_scan_workers.saturating_sub(1);
            state.scans = state.scans.saturating_sub(1);
            if !state.closing {
                let wanted = state
                    .prewarm_scan_queue
                    .len()
                    .min(MAX_PREWARM_SCAN_WORKERS);
                if wanted > state.prewarm_scan_workers {
                    state.prewarm_scan_workers += 1;
                    state.scans += 1;
                    respawn_playing = Some(state.play != Play::Nothing);
                }
            }
        }
        self.shared.changed.notify_all();
        if let Some(playing) = respawn_playing {
            let shared = Arc::clone(&self.shared);
            if spawn("fn64-aot-prewarm-scan", move || {
                shared.run_prewarm_scan_worker(playing);
            })
            .is_err()
            {
                let mut state = self
                    .shared
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.prewarm_scan_workers = state.prewarm_scan_workers.saturating_sub(1);
                state.scans = state.scans.saturating_sub(1);
                drop(state);
                self.shared.changed.notify_all();
            }
        }
    }
}

/// RAII guard for one off-lock pre-warm scan target. On panic unwind before
/// normal lock re-acquisition, removes `target` from `prewarm_scan_in_flight`
/// so future pre-warm calls are never wedged.
struct PrewarmInFlightGuard {
    shared: Arc<Shared>,
    target: Option<EffectiveRomSource>,
}

impl PrewarmInFlightGuard {
    fn disarm(&mut self) -> Option<EffectiveRomSource> {
        self.target.take()
    }
}

impl Drop for PrewarmInFlightGuard {
    fn drop(&mut self) {
        if let Some(target) = self.target.take() {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.prewarm_scan_in_flight.remove(&target);
            state.cancelled_prewarms.remove(&target);
            drop(state);
            self.shared.changed.notify_all();
            (self.shared.notify)();
        }
    }
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    notify: Box<dyn Fn() + Send + Sync>,
    cache: Cache,
    outer_paths: ProfilePaths,
    engine: std::sync::RwLock<Result<Engine, String>>,
    profile: ProfileState,
    beside_game: BesideGame,
    cores: usize,
    #[cfg(test)]
    prewarm_scan_active: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    prewarm_scan_peak: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    prewarm_scan_total: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    prewarm_scan_hook: Mutex<Option<Arc<dyn Fn(&EffectiveRomSource) + Send + Sync>>>,
    #[cfg(test)]
    shelf_scan_hook: Mutex<Option<Arc<dyn Fn(&EffectiveRomSource) + Send + Sync>>>,
    #[cfg(test)]
    prewarm_worker_retire_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    #[cfg(test)]
    lock_wait_hook: Mutex<Option<Arc<dyn Fn(&str) + Send + Sync>>>,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("a native build worker panicked")
    }

    fn effective_slots(&self, state: &State) -> usize {
        worker_count(self.cores, state.concurrency)
    }

    fn rules(&self, state: &State) -> Rules {
        Rules {
            automatic: state.automatic,
            beside_game: if state.finishing {
                BesideGame::Hold
            } else {
                self.beside_game
            },
            workers: self.effective_slots(state),
        }
    }

    /// Look again at what all windows of the profile share, and do what the
    /// policy says about it. Builds only start, go on to compile and publish
    /// right after this, under the same mutex. Returns whether anything changed.
    fn advance(self: &Arc<Self>, state: &mut State) -> bool {
        let unknown = |what: &str, error: std::io::Error| {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| eprintln!("[fn64-shell] native builds cannot tell {what}: {error}"));
        };
        state.profile_play = self.profile.play(state.play).unwrap_or_else(|error| {
            unknown("whether a game is running, so they wait", error);
            Play::Match
        });
        match self.profile.automatic() {
            Ok(on) => state.automatic = on,
            Err(error) => unknown("whether they are switched off", error),
        }
        match self.profile.play_while_building() {
            Ok(on) => state.play_while_building = on,
            Err(error) => unknown("whether play-while-building is enabled", error),
        }
        match self.profile.build_concurrency() {
            Ok(concurrency) => state.concurrency = concurrency,
            Err(error) => unknown("what build concurrency is configured", error),
        }
        let asked_to_stop = |run: &Running| {
            let lock_marked = run
                .lock
                .as_ref()
                .is_some_and(|lock| lock.metadata().is_ok_and(|file| file.len() > 0));
            #[cfg(windows)]
            let marker_set = run
                .stop_marker
                .as_ref()
                .is_some_and(|marker| marker.is_file());
            #[cfg(not(windows))]
            let marker_set = false;
            lock_marked || marker_set
        };
        let stopped: Vec<EffectiveRomSource> = state
            .running
            .iter()
            .filter(|run| !run.cancelled && asked_to_stop(run))
            .map(|running| running.build.job.key.clone())
            .collect();
        for target in &stopped {
            state.stop(target);
        }
        let now = Instant::now();
        for running in &mut state.running {
            if let Some(patience) = &mut running.patience {
                if !patience.over && patience.until <= now {
                    patience.over = true;
                    if let Some(leash) = &mut running.leash {
                        leash.kill();
                    }
                }
            }
        }
        self.replan(state);
        self.drive(state) || !stopped.is_empty()
    }

    /// Queue the automatic builds and trials the shelf (and optional active
    /// soft-patched/mod-profiled target) calls for.
    fn replan(&self, state: &mut State) {
        // A process that cannot run them leaves the player's button alone.
        if !aot_policy::automatic_may_run(self.rules(state), state.play) {
            return;
        }
        let waiting: HashMap<EffectiveRomSource, usize> = state
            .waiting
            .iter()
            .enumerate()
            .map(|(at, job)| (job.key.clone(), at))
            .collect();
        let auto_order_base: u64 = if state.manual_waiting_order.is_empty() {
            0
        } else {
            state
                .waiting
                .iter()
                .map(|job| job.order)
                .max()
                .map_or(0, |max| max.saturating_add(1))
        };
        let mut order: u64 = auto_order_base;
        let mut consider = |state: &mut State, key: EffectiveRomSource, source: Source| {
            let current_order = order;
            order = order.saturating_add(1);
            if state.auto_suppressed.contains(&key) {
                return;
            }
            if let Some(at) = waiting.get(&key) {
                let job = &mut state.waiting[*at];
                if job.reason.is_automatic() && !state.manual_waiting_order.contains(&key) {
                    job.order = current_order;
                }
            } else {
                let in_flight = state
                    .running
                    .iter()
                    .any(|run| !run.cancelled && run.build.job.key == key);
                let is_refresh = state
                    .standings
                    .get(&key)
                    .is_some_and(is_refresh_standing);
                let eligible = !in_flight
                    && (is_refresh
                        || matches!(
                            state.phases.get(&key),
                            Some(Phase::InstantReady | Phase::Untried)
                        ));
                if eligible {
                    let due = state.standings.get(&key).and_then(|standing| {
                        Work::after(standing)
                            .zip(aot_policy::reason_to_build(source, standing))
                    });
                    if let Some((work, reason)) = due {
                        if !is_refresh {
                            let phase = Phase::waiting_for(work);
                            state.phases.insert(key.clone(), phase);
                        }
                        state.waiting.push(Job {
                            key,
                            work,
                            reason,
                            order: current_order,
                        });
                    }
                }
            }
        };
        if let Some(active) = state.active_target.clone() {
            consider(state, active, Source::Played);
        }
        for game in std::mem::take(&mut state.shelf) {
            consider(state, EffectiveRomSource::BaseRom(game.path.clone()), game.source);
            state.shelf.push(game);
        }
    }

    /// Carry out what the policy says now. Returns whether anything changed.
    fn drive(self: &Arc<Self>, state: &mut State) -> bool {
        if state.closing || state.idle() {
            return false;
        }
        state.normalize_waiting();
        let mut changed = false;

        // Reconcile foreground Launch promotion on an already-running build:
        // a build spawned at gameplay pace (`Pace::Background`), background
        // priority, or reduced core count must be restarted when the player is
        // waiting on it and gameplay has ended (`Play::Nothing`), preserving
        // compiled shards.
        let promoted_underbudget: Vec<EffectiveRomSource> = if state.profile_play == Play::Nothing {
            state
                .running
                .iter()
                .filter(|run| {
                    !run.cancelled
                        && run.build.job.work == Work::Build
                        && matches!(run.build.job.reason, Reason::Launch { .. })
                        && (run.build.pace != Pace::Full
                            || !run.foreground_process
                            || run.compiler_jobs
                                < aot_policy::compiler_jobs(
                                    self.cores,
                                    1,
                                    run.build.job.reason,
                                    Pace::Full,
                                ))
                })
                .map(|run| run.build.job.key.clone())
                .collect()
        } else {
            Vec::new()
        };
        for target in promoted_underbudget {
            if let Some(job) = state.kill(&target) {
                if !state.standings.get(&target).is_some_and(is_refresh_standing) {
                    state.phases.insert(target, Phase::waiting_for(job.work));
                }
                state.waiting.push(job);
                changed = true;
            }
        }
        if changed {
            state.normalize_waiting();
        }

        let live: Vec<Build<EffectiveRomSource>> = state
            .running
            .iter()
            .filter(|running| !running.cancelled)
            .map(|running| running.build.clone())
            .collect();
        // One build per target: its cancelled one has to be gone first.
        let ready: Vec<Job<EffectiveRomSource>> = state
            .waiting
            .iter()
            .filter(|job| state.running.iter().all(|run| run.build.job.key != job.key))
            .cloned()
            .collect();
        let rules = self.rules(state);
        let steps = aot_policy::decide(rules, state.profile_play, &ready, &live);
        let total_budget = aot_policy::default_shard_compile_jobs(self.cores);
        let slots = rules.workers.max(1);

        // First apply PutBack and Cancel steps so freed slots and kills happen
        // before budget-checked Start steps.
        let mut starts = Vec::new();
        for step in steps {
            match step {
                Step::Start(target, pace) => starts.push((target, pace)),
                Step::PutBack(target) => {
                    let job = state.kill(&target).expect("only live builds are put back");
                    if !state.standings.get(&target).is_some_and(is_refresh_standing) {
                        state.phases.insert(target, Phase::waiting_for(job.work));
                    }
                    state.waiting.push(job);
                    state.normalize_waiting();
                    // Even if that game is over before this process ended.
                    state.closing |= state.finishing;
                    changed = true;
                }
                Step::Cancel(target) => {
                    state.cancel(&target);
                    changed = true;
                }
            }
        }

        // Enforce strict total core budget across concurrent non-launch builds:
        // pre-budget background slots against `slots` (`rules.workers`) so
        // staggered arrivals never over-subscribe or churn running builds, and
        // on a live `1 -> 2` concurrency switch put back any over-budgeted
        // build (preserving its compiled shards) until it reaps so total live
        // compiler jobs never exceed `total_budget`.
        for (target, pace) in starts {
            let Some(job) = state.waiting.iter().find(|j| j.key == target).cloned() else {
                continue;
            };
            let is_launch = matches!(job.reason, Reason::Launch { .. });
            if job.work == Work::Build && pace == Pace::Full && !is_launch {
                let desired_jobs =
                    aot_policy::compiler_jobs(self.cores, slots, job.reason, pace);
                let running_build_jobs: usize = state
                    .running
                    .iter()
                    .filter(|r| r.build.job.work == Work::Build)
                    .map(|r| r.compiler_jobs)
                    .sum();
                if running_build_jobs.saturating_add(desired_jobs) > total_budget {
                    let over_budget: Vec<EffectiveRomSource> = state
                        .running
                        .iter()
                        .filter(|r| {
                            !r.cancelled
                                && r.build.job.work == Work::Build
                                && !matches!(r.build.job.reason, Reason::Launch { .. })
                                && r.compiler_jobs > desired_jobs
                        })
                        .map(|r| r.build.job.key.clone())
                        .collect();
                    for over in over_budget {
                        if let Some(put_back) = state.kill(&over) {
                            if !state.standings.get(&over).is_some_and(is_refresh_standing) {
                                state
                                    .phases
                                    .insert(over, Phase::waiting_for(put_back.work));
                            }
                            state.waiting.push(put_back);
                            changed = true;
                        }
                    }
                    state.normalize_waiting();
                    // Defer starting `target` until exiting over-budget processes reap.
                    continue;
                }
                self.start(state, &target, pace, desired_jobs, false);
                changed = true;
            } else {
                let desired_jobs = aot_policy::compiler_jobs(
                    self.cores,
                    if is_launch { 1 } else { slots },
                    job.reason,
                    pace,
                );
                self.start(state, &target, pace, desired_jobs, is_launch);
                changed = true;
            }
        }
        if changed {
            self.changed.notify_all();
        }
        if !state.watching && !state.idle() {
            let shared = Arc::clone(self);
            state.watching = spawn("fn64-aot-watch", move || shared.watch()).is_ok();
        }
        changed
    }

    fn start(
        self: &Arc<Self>,
        state: &mut State,
        target: &EffectiveRomSource,
        pace: Pace,
        compiler_jobs: usize,
        foreground_process: bool,
    ) {
        let waiting = state.waiting.iter().position(|job| &job.key == target);
        let job = state.waiting.remove(waiting.expect("started builds wait"));
        let work = job.work;
        let now = Instant::now();
        let initial_phase = match work {
            Work::Build => Phase::Discovering,
            Work::Trial => Phase::Trying,
        };
        state.running.push(Running {
            build: Build { job, pace },
            started_at: now,
            stage_started_at: now,
            live_phase: initial_phase,
            compiler_jobs,
            foreground_process,
            patience: None,
            leash: None,
            lock: None,
            #[cfg(windows)]
            stop_marker: None,
            cancelled: false,
        });
        let shared = Arc::clone(self);
        let owned = target.clone();
        if let Err(error) = spawn("fn64-aot-build", move || shared.run(&owned, work, pace)) {
            state.running.pop();
            if !state.standings.get(target).is_some_and(is_refresh_standing) {
                let phase = Phase::Failed(format!("cannot start a build: {error}"));
                state.phases.insert(target.clone(), phase);
            }
        }
    }

    /// Bounded background ROM-hashing worker servicing `prewarm_scan_queue`.
    /// Runs at most [`MAX_PREWARM_SCAN_WORKERS`] concurrent threads even on
    /// large folder imports and deduplicates against concurrent shelf scans.
    fn run_prewarm_scan_worker(self: &Arc<Self>, initial_playing: bool) {
        if initial_playing {
            aot_guard::run_thread_in_background();
        }
        #[cfg(test)]
        {
            let active = self
                .prewarm_scan_active
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            self.prewarm_scan_peak
                .fetch_max(active, std::sync::atomic::Ordering::SeqCst);
        }
        let mut worker_guard = PrewarmScanWorkerGuard {
            shared: Arc::clone(self),
            armed: true,
        };
        loop {
            let next = {
                let mut state = self.state();
                let popped = loop {
                    if state.closing {
                        break None;
                    }
                    let Some(target) = state.prewarm_scan_queue.pop_front() else {
                        break None;
                    };
                    state.prewarm_scan_queued.remove(&target);
                    if state.cancelled_prewarms.remove(&target)
                        || state.auto_suppressed.contains(&target)
                        || !state.automatic
                    {
                        continue;
                    }
                    let in_flight = state
                        .running
                        .iter()
                        .any(|run| !run.cancelled && run.build.job.key == target)
                        || state.waiting.iter().any(|job| job.key == target);
                    if in_flight {
                        continue;
                    }
                    if let Some(standing) = state.standings.get(&target).cloned() {
                        if let Some((work, reason)) = Work::after(&standing)
                            .zip(aot_policy::reason_to_build(Source::Added, &standing))
                        {
                            let order = (u64::MAX / 2).saturating_add(state.prewarm_seq);
                            state.prewarm_seq = state.prewarm_seq.saturating_add(1);
                            if !is_refresh_standing(&standing) {
                                state.phases.insert(target.clone(), Phase::waiting_for(work));
                            }
                            state.waiting.push(Job {
                                key: target,
                                work,
                                reason,
                                order,
                            });
                            self.advance(&mut state);
                        }
                        continue;
                    }
                    // Interleaving closed: keep `target` in `prewarm_scan_in_flight`
                    // mapped to its intent epoch from pop until scan completion
                    // under `state` so an overlapping `prewarm_batch` + cancel
                    // cannot run a duplicate scan, while a fresh explicit
                    // reimport after `cancel_all()` can refresh the intent epoch.
                    let epoch = state.cancel_all_epoch;
                    state.prewarm_scan_in_flight.insert(target.clone(), epoch);
                    break Some((target, epoch));
                };
                if popped.is_none() {
                    // Interleaving closed: retire this worker atomically under
                    // the exact same mutex that observed `prewarm_scan_queue`
                    // empty so a concurrent `prewarm_targets()` cannot observe
                    // `prewarm_scan_workers > 0` and skip spawning a worker.
                    state.prewarm_scan_workers = state.prewarm_scan_workers.saturating_sub(1);
                    state.scans = state.scans.saturating_sub(1);
                    worker_guard.disarm();
                    self.changed.notify_all();
                    #[cfg(test)]
                    self.prewarm_scan_active
                        .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                }
                popped
            };
            let Some((target, popped_epoch)) = next else {
                #[cfg(test)]
                {
                    let hook = self
                        .prewarm_worker_retire_hook
                        .lock()
                        .expect("prewarm_worker_retire_hook poisoned")
                        .clone();
                    if let Some(hook) = hook {
                        hook();
                    }
                }
                break;
            };
            let mut in_flight_guard = PrewarmInFlightGuard {
                shared: Arc::clone(self),
                target: Some(target.clone()),
            };
            #[cfg(test)]
            self.prewarm_scan_total
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            #[cfg(test)]
            {
                let hook = self
                    .prewarm_scan_hook
                    .lock()
                    .expect("prewarm_scan_hook poisoned")
                    .clone();
                if let Some(hook) = hook {
                    hook(&target);
                }
            }
            let (standing, crashed_early, meta) =
                match RomImage::read_target(&target, &self.outer_paths) {
                    Ok(img) => {
                        let (standing, crashed) = self.cache.scan_standing(&img.sha256);
                        let meta = self.cache.inspect_meta(&img.sha256);
                        (standing, crashed, meta)
                    }
                    Err(reason) => (
                        Standing::Failed(reason.clone()),
                        false,
                        GameCacheMeta {
                            failure_reason: Some(reason),
                            ..GameCacheMeta::default()
                        },
                    ),
                };
            let mut state = self.state();
            let effective_epoch = in_flight_guard
                .disarm()
                .and_then(|done_target| state.prewarm_scan_in_flight.remove(&done_target))
                .unwrap_or(popped_epoch);
            state
                .phases
                .entry(target.clone())
                .or_insert_with(|| (&standing).into());
            if crashed_early {
                state.early_crashes.insert(target.clone());
            } else {
                state.early_crashes.remove(&target);
            }
            state.meta.insert(target.clone(), meta);
            let cancelled = state.cancelled_prewarms.remove(&target)
                || state.auto_suppressed.contains(&target)
                || state.cancel_all_epoch != effective_epoch;
            let in_flight = state
                .running
                .iter()
                .any(|run| !run.cancelled && run.build.job.key == target)
                || state.waiting.iter().any(|job| job.key == target);
            if cancelled {
                // Interleaving closed: a stale pre-warm scan from an older
                // epoch finishing after an explicit user request already
                // completed to Ready must not reinsert `auto_suppressed`.
                if !in_flight && !state.has_fresh_intent_after_scan(&target, effective_epoch) {
                    state.auto_suppressed.insert(target.clone());
                }
            } else {
                let known_standing = state
                    .standings
                    .entry(target.clone())
                    .or_insert(standing)
                    .clone();
                if !state.closing && state.automatic && !in_flight {
                    if let Some((work, reason)) = Work::after(&known_standing)
                        .zip(aot_policy::reason_to_build(Source::Added, &known_standing))
                    {
                        let order = (u64::MAX / 2).saturating_add(state.prewarm_seq);
                        state.prewarm_seq = state.prewarm_seq.saturating_add(1);
                        if !is_refresh_standing(&known_standing) {
                            state.phases.insert(target.clone(), Phase::waiting_for(work));
                        }
                        state.waiting.push(Job {
                            key: target,
                            work,
                            reason,
                            order,
                        });
                    }
                }
            }
            self.advance(&mut state);
            drop(state);
            (self.notify)();
        }
    }

    /// Follow what other windows do, while there is work.
    fn watch(self: Arc<Self>) {
        let mut state = self.state();
        while !state.closing && !state.idle() {
            state = self
                .changed
                .wait_timeout(state, PLAY_POLL)
                .expect("a native build worker panicked")
                .0;
            if self.advance(&mut state) {
                drop(state);
                (self.notify)();
                state = self.state();
            }
        }
        state.watching = false;
    }

    fn run(self: &Arc<Self>, target: &EffectiveRomSource, work: Work, pace: Pace) {
        if pace == Pace::Background {
            aot_guard::run_thread_in_background();
        }
        let result = self.do_work(target, work, pace);
        let refreshed_meta = RomImage::read_target(target, &self.outer_paths)
            .ok()
            .map(|img| self.cache.inspect_meta(&img.sha256));
        let (cache_total_bytes, cache_entry_count) = self.cache.footprint();
        let free_space_bytes = self.probe_free_space();
        let mut state = self.state();
        state.cache_total_bytes = cache_total_bytes;
        state.cache_entry_count = cache_entry_count;
        if free_space_bytes.is_some() {
            state.free_space_bytes = free_space_bytes;
        }
        if let Some(meta) = refreshed_meta {
            state.meta.insert(target.clone(), meta);
        }
        let at = state
            .running
            .iter()
            .position(|running| &running.build.job.key == target)
            .expect("only its own thread removes a build");
        let running = state.running.remove(at);
        let standing = match result {
            Ok(standing) => Some(standing),
            Err(Stop::Failed(reason) | Stop::Rejected { reason, .. }) if !running.cancelled => {
                Some(Standing::Failed(reason))
            }
            Err(_) => None,
        };
        if let Some(standing) = standing.filter(|_| !state.closing) {
            if let Standing::Failed(reason) = &standing {
                eprintln!(
                    "[fn64-shell] native build of {} failed: {reason}",
                    target.display_label()
                );
            }
            // Opus R1 S1: when a finishing process (`--finish-native-build`)
            // just trialed an already-finished `Untried` build so the game is
            // immediately ready for native play, settle here rather than
            // immediately starting a full observed-plan recompile in the same
            // finisher pass; a later home window or post-play refresh upgrades it.
            if state.finishing
                && work == Work::Trial
                && running.build.job.reason != Reason::ObservedUpdated
                && standing == Standing::RefreshObserved
            {
                state.waiting.retain(|job| &job.key != target);
                state.phases.insert(target.clone(), Phase::Ready);
                state.standings.insert(target.clone(), Standing::Current);
            } else {
                // It may have finished before the kill of a put-back reached it.
                let waiting = state.waiting.iter().position(|job| &job.key == target);
                let job = match waiting {
                    Some(at) => Some(state.waiting.remove(at)),
                    None => (!running.cancelled).then_some(running.build.job),
                };
                let next = Work::after(&standing);
                let phase = match (next, job) {
                    (Some(work), Some(job)) => {
                        state.waiting.push(Job { work, ..job });
                        Some(if is_refresh_standing(&standing) {
                            Phase::Ready
                        } else {
                            Phase::waiting_for(work)
                        })
                    }
                    // The player stopped it: see [`State::stop`].
                    (Some(_), None) if !state.standings.contains_key(target) => None,
                    _ => Some((&standing).into()),
                };
                if let Some(phase) = phase {
                    if !matches!(phase, Phase::Queued | Phase::TrialQueued) {
                        state.manual_waiting_order.remove(target);
                    }
                    state.phases.insert(target.clone(), phase);
                    state.standings.insert(target.clone(), standing);
                    state.early_crashes.remove(target);
                }
            }
        }
        self.advance(&mut state);
        drop(state);
        self.changed.notify_all();
        (self.notify)();
    }

    /// See [`AotManager::recheck`]. Keeps the synchronous path fast (used by
    /// `game/window.rs` on the window thread) and refreshes cache footprint and
    /// metadata asynchronously on a background worker.
    fn recheck(self: &Arc<Self>, target: &EffectiveRomSource) -> Result<(), String> {
        let sha = RomImage::read_target(target, &self.outer_paths)?.sha256;
        let looked = self.cache.before_restart(&sha);
        let (standing, refusal) = looked.map_err(io("cannot read its earlier starts"))?;
        let crashed_early = refusal.as_deref() == Some(native_start::CRASHED_ONCE);
        let mut state = self.state();
        if state.phases.get(target).is_some_and(Phase::is_ready) {
            state.phases.insert(target.clone(), (&standing).into());
            state.standings.insert(target.clone(), standing);
            if crashed_early {
                state.early_crashes.insert(target.clone());
            } else {
                state.early_crashes.remove(target);
            }
            self.advance(&mut state);
        }
        drop(state);
        (self.notify)();
        let shared = Arc::clone(self);
        let owned_target = target.clone();
        let _ = spawn("fn64-aot-recheck-meta", move || {
            let meta = shared.cache.inspect_meta(&sha);
            let (cache_total_bytes, cache_entry_count) = shared.cache.footprint();
            let mut state = shared.state();
            state.meta.insert(owned_target, meta);
            state.cache_total_bytes = cache_total_bytes;
            state.cache_entry_count = cache_entry_count;
            drop(state);
            (shared.notify)();
        });
        refusal.map_or(Ok(()), Err)
    }

    fn probe_free_space(&self) -> Option<u64> {
        let target = if self.cache.root.exists() {
            self.cache.root.as_path()
        } else {
            self.cache.root.parent().unwrap_or(self.cache.root.as_path())
        };
        free_space(target).ok()
    }

    fn engine_readiness(&self, free_space_bytes: Option<u64>) -> EngineReadiness {
        let revision = (!self.cache.revision.is_empty()).then(|| self.cache.revision.clone());
        let engine_guard = self.engine.read().unwrap_or_else(|e| e.into_inner());
        match &*engine_guard {
            Ok(engine) => {
                // `Engine::open` already validated `toolchain_bin/rustc` at startup;
                // never block the UI thread with synchronous filesystem `stat` calls.
                let low_space = free_space_bytes
                    .is_some_and(|free| free < engine.free_space_floor);
                let requirement_note = if low_space {
                    format!(
                        "Low disk space: native builds require at least {} GB free.",
                        engine.free_space_floor.div_ceil(1_000_000_000)
                    )
                } else {
                    format!(
                        "Local native engine ready ({} / rustc + linker / >= {} GB free required).",
                        self.cache.revision,
                        engine.free_space_floor.div_ceil(1_000_000_000),
                    )
                };
                EngineReadiness {
                    revision,
                    available: !low_space,
                    toolchain_present: true,
                    free_space_bytes,
                    free_space_floor_bytes: engine.free_space_floor,
                    requirement_note,
                }
            }
            Err(reason) => EngineReadiness {
                revision,
                available: false,
                toolchain_present: false,
                free_space_bytes,
                free_space_floor_bytes: FREE_SPACE_FLOOR,
                requirement_note: reason.clone(),
            },
        }
    }

    fn progress(&self, target: &EffectiveRomSource, phase: Phase) {
        let mut state = self.state();
        let is_refresh = state.standings.get(target).is_some_and(is_refresh_standing);
        if let Some(running) = state.live(target) {
            if running.live_phase != phase {
                running.stage_started_at = Instant::now();
                running.live_phase = phase.clone();
            }
            if !is_refresh {
                state.phases.insert(target.clone(), phase);
            }
        }
        drop(state);
        (self.notify)();
    }

    /// The build of `target`, unless it was cancelled or everything is closing.
    fn uninterrupted<'a>(
        &self,
        state: &'a mut State,
        target: &EffectiveRomSource,
    ) -> Result<&'a mut Running, Stop> {
        if state.closing {
            return Err(Stop::Interrupted);
        }
        state.live(target).ok_or(Stop::Interrupted)
    }

    /// Do `work` for `target` and return where that leaves it. If it already
    /// stands elsewhere, because it was not looked at or another window got
    /// there first, that is the answer.
    fn do_work(
        self: &Arc<Self>,
        target: &EffectiveRomSource,
        work: Work,
        pace: Pace,
    ) -> Result<Standing, Stop> {
        let engine = self
            .engine
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .map_err(Stop::Failed)?;
        let engine = &engine;
        self.progress(
            target,
            match work {
                Work::Build => Phase::Discovering,
                Work::Trial => Phase::Trying,
            },
        );
        let image = RomImage::read_target(target, &self.outer_paths)?;
        let sha = &image.sha256;
        self.wait_for_stops(target)?;
        let lock = self.lock(target, sha, BUILD_LOCK)?;
        // A copy of this ROM, or another fn64, may have built it meanwhile.
        let asked = {
            let mut state = self.state();
            let running = self.uninterrupted(&mut state, target)?;
            running.lock = Some(lock);
            #[cfg(windows)]
            {
                running.stop_marker = Some(self.cache.stop_marker(sha));
            }
            running.build.job.reason.asks_again()
        };
        let mut standing = self.cache.standing(sha);
        if let Standing::Failed(reason) = &standing {
            if !asked {
                return Err(Stop::Failed(reason.clone()));
            }
            // The player asks for another chance. A build that is there needs
            // another trial, not the minutes of being built the same again.
            const WHAT: &str = "cannot forget an earlier failure";
            if self.cache.forgive(sha).map_err(io(WHAT))? {
                standing = self.cache.standing(sha);
            }
        }
        let is_refresh = is_refresh_standing(&standing);
        let failed = matches!(standing, Standing::Failed(_));
        let due = if failed {
            Some(Work::Build)
        } else {
            Work::after(&standing)
        };
        if due != Some(work) {
            return Ok(standing);
        }
        let result = match work {
            Work::Build => self.compile(engine, target, &image, pace).map(Some),
            Work::Trial => self.try_out(engine, target, &image, is_refresh),
        };
        // First, so there is room for the record.
        if work == Work::Build && !matches!(result, Err(Stop::Interrupted)) {
            if let Err(error) = std::fs::remove_dir_all(self.cache.scratch(sha)) {
                eprintln!("[fn64-shell] cannot remove a build's scratch folder: {error}");
            }
        }
        match result {
            Ok(Some(built_identity)) => {
                // Verify readback against the exact identity we just produced
                // so a concurrent `observed/plan.json` update during the build
                // is not misreported as readback corruption.
                let readback = self.cache.standing_for(sha, &built_identity);
                if Work::after(&readback) == Some(work) {
                    return Err(Stop::Failed(
                        "its native game cannot be read back".to_owned(),
                    ));
                }
                Ok(self.cache.standing(sha))
            }
            Ok(None) => Ok(self.cache.standing(sha)),
            Err(Stop::Rejected { reason, identity }) => {
                // N1: record failure against the exact identity that was built/tried.
                if let Err(error) = self.cache.record_failure_for(sha, identity.clone(), &reason) {
                    eprintln!("[fn64-shell] cannot record a failed native build: {error}");
                }
                let after = self.cache.standing(sha);
                if matches!(
                    after,
                    Standing::Current | Standing::RefreshObserved | Standing::RefreshUntried
                ) {
                    eprintln!(
                        "[fn64-shell] native refresh build of {} failed (keeping active native build): {reason}",
                        target.display_label()
                    );
                    Ok(after)
                } else if !matches!(after, Standing::Failed(_)) {
                    // A newer observed plan arrived while this build was failing;
                    // the newer plan was never built and must not be marked Failed.
                    eprintln!(
                        "[fn64-shell] native build of {} failed on an older observed plan (retrying newer plan): {reason}",
                        target.display_label()
                    );
                    Ok(after)
                } else {
                    Err(Stop::Rejected { reason, identity })
                }
            }
            Err(Stop::Failed(reason)) if is_refresh => {
                // Transient error during a background refresh keeps the active
                // working native build intact and lets a later process retry.
                eprintln!(
                    "[fn64-shell] native refresh build of {} stopped (keeping active native build): {reason}",
                    target.display_label()
                );
                Ok(Standing::Current)
            }
            Err(stop) => Err(stop),
        }
    }

    /// The interleaving closed here: the player stops a build and asks for it
    /// again, and the thread of that Stop, slowed by a large ROM, writes to
    /// the lock file only once the new build holds it.
    fn wait_for_stops(&self, target: &EffectiveRomSource) -> Result<(), Stop> {
        let mut state = self.state();
        while state.stops > 0 {
            self.uninterrupted(&mut state, target)?;
            state = self
                .changed
                .wait_timeout(state, PLAY_POLL)
                .expect("a native build worker panicked")
                .0;
        }
        Ok(())
    }

    /// Wait for the lock `name` of `sha`, unless `target`'s build is interrupted.
    fn lock(&self, target: &EffectiveRomSource, sha: &str, name: &str) -> Result<File, Stop> {
        const WHAT: &str = "cannot lock the native cache folder";
        let lock = self.cache.lock_file(sha, name).map_err(io(WHAT))?;
        let (mut waited, mut requested) = (false, false);
        loop {
            let locked = match lock.try_lock() {
                Ok(()) => true,
                Err(TryLockError::WouldBlock) => false,
                Err(TryLockError::Error(error)) => return Err(io(WHAT)(error).into()),
            };
            let mut state = self.state();
            let reason = self.uninterrupted(&mut state, target)?.build.job.reason;
            // Text in the file stops the build that gets the lock. That is
            // right for one that waited: the player did not stop the one
            // before it to see it go on here. Without a wait the text is old.
            //
            // It is old for a requested build too, even if something holds the
            // lock for an instant just then. Cleared once and not again when
            // the lock is free: a Stop may have come in between.
            let was_requested = std::mem::replace(&mut requested, !reason.is_automatic());
            if (locked && !waited) || (requested && !was_requested) {
                lock.set_len(0).map_err(io(WHAT))?;
                #[cfg(windows)]
                if name == BUILD_LOCK {
                    remove_if_there(&self.cache.stop_marker(sha)).map_err(io(WHAT))?;
                }
            }
            if locked {
                return Ok(lock);
            }
            #[cfg(test)]
            {
                let hook = self
                    .lock_wait_hook
                    .lock()
                    .expect("lock_wait_hook poisoned")
                    .clone();
                if let Some(hook) = hook {
                    hook(name);
                }
            }
            waited = true;
            drop(
                self.changed
                    .wait_timeout(state, PLAY_POLL)
                    .expect("a native build worker panicked"),
            );
        }
    }

    /// Forget the builder's processes, for the caller to drop.
    fn take_leash(&self, target: &EffectiveRomSource) -> Option<BuildLeash> {
        let mut state = self.state();
        let mut running = state.running.iter_mut();
        running
            .find(|running| &running.build.job.key == target)
            .and_then(|running| running.leash.take())
    }

    /// Run `command` for `target` and hand on each line it prints. `line` says
    /// whether that is a sign of life; without one for as long as `patience`
    /// the command is killed. Returns how it ended and whether that was why.
    fn supervise(
        self: &Arc<Self>,
        target: &EffectiveRomSource,
        #[allow(unused_mut)] mut command: Command,
        stderr: File,
        patience: Option<Duration>,
        mut line: impl FnMut(&str) -> bool,
    ) -> Result<(ExitStatus, bool), Stop> {
        let wait = || {
            let until = Instant::now() + patience?;
            Some(Patience { until, over: false })
        };
        let mut child = {
            // Spawned under the lock, so a kill or shutdown sees every
            // child, and each guard inherits only its own pipe.
            let mut state = self.state();
            self.advance(&mut state);
            self.uninterrupted(&mut state, target)?;
            #[cfg(not(windows))]
            let (builder, leash) = {
                let Guarded { builder, leash } = aot_guard::spawn(&command, stderr.into())
                    .map_err(io("cannot start a native build's process"))?;
                (builder, BuildLeash(leash))
            };
            #[cfg(windows)]
            let (builder, leash) = {
                let builder = command
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::piped())
                    .stderr(stderr)
                    .spawn()
                    .map_err(io("cannot start a native build's process"))?;
                let leash = BuildLeash::new(builder.id());
                (builder, leash)
            };
            let running = self.uninterrupted(&mut state, target)?;
            running.leash = Some(leash);
            running.patience = wait();
            builder
        };
        let stdout = child.stdout.take().expect("the child's stdout is piped");
        #[cfg(not(windows))]
        let status = {
            std::thread::scope(|scope| {
                // The end of its output says nothing about the child: a compiler
                // it left behind can hold the pipe open, and the child can close
                // it and go on. So its exit is awaited beside it, and whatever is
                // left of the group dies before the child is reaped below.
                let end = std::thread::Builder::new().spawn_scoped(scope, || {
                    aot_guard::wait_for_exit(&child);
                    drop(self.take_leash(target));
                });
                if let Err(error) = end {
                    eprintln!("[fn64-shell] cannot watch a native build: {error}");
                    drop(self.take_leash(target));
                }
                for text in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if line(&text) && patience.is_some() {
                        if let Some(running) = self.state().live(target) {
                            // Too late once it is over: it is being killed.
                            if running.patience.as_ref().is_some_and(|now| !now.over) {
                                running.patience = wait();
                            }
                        }
                    }
                }
            });
            child.wait().map_err(io("lost a native build's process"))?
        };
        #[cfg(windows)]
        let status = {
            let mut waited: Option<std::io::Result<ExitStatus>> = None;
            std::thread::scope(|scope| {
                let end = std::thread::Builder::new().spawn_scoped(scope, || {
                    let result = child.wait();
                    if let Some(mut leash) = self.take_leash(target) {
                        leash.disarm();
                    }
                    result
                });
                for text in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if line(&text) && patience.is_some() {
                        if let Some(running) = self.state().live(target) {
                            // Too late once it is over: it is being killed.
                            if running.patience.as_ref().is_some_and(|now| !now.over) {
                                running.patience = wait();
                            }
                        }
                    }
                }
                waited = match end {
                    Ok(handle) => Some(handle.join().expect("native build wait thread panicked")),
                    Err(error) => {
                        eprintln!("[fn64-shell] cannot watch a native build: {error}");
                        drop(self.take_leash(target));
                        None
                    }
                };
            });
            waited
                .unwrap_or_else(|| child.wait())
                .map_err(io("lost a native build's process"))?
        };
        let mut state = self.state();
        let patience = state.live(target).and_then(|running| running.patience.take());
        self.advance(&mut state);
        self.uninterrupted(&mut state, target)?;
        Ok((status, patience.is_some_and(|patience| patience.over)))
    }

    /// Try the finished build of `target`: see [`crate::aot_trial`]. Needs the
    /// build lock, so nothing replaces it meanwhile.
    fn try_out(
        self: &Arc<Self>,
        engine: &Engine,
        target: &EffectiveRomSource,
        image: &RomImage,
        is_refresh: bool,
    ) -> Result<Option<CacheIdentity>, Stop> {
        const WHAT: &str = "cannot record a trial";
        let sha = &image.sha256;
        let dir = self.cache.dir(sha);
        engine.check_space(&dir)?;
        remove_stagings(&dir).map_err(io("cannot clean the native cache folder"))?;
        let expected = self.cache.identity_for(sha);
        let (build, executable) = if is_refresh {
            let Some(cand) = self.cache.intact_refresh(sha, &expected) else {
                // `observed/plan.json` changed before this trial started.
                return Ok(None);
            };
            (cand, self.cache.refresh_executable(sha))
        } else {
            // Opus R1 S1: allow trialing an intact finished build of this
            // engine even when a newer `observed/plan.json` was flushed at exit.
            let build = self
                .cache
                .intact_for_engine(sha, &expected)
                .ok_or(Stop::Interrupted)?;
            (build, self.cache.executable(sha))
        };
        let built_identity = build.identity.clone();
        let mut record = if is_refresh {
            self.cache.refresh_trials(sha, &build.executable_sha256)
        } else {
            self.cache.trials(sha, &build.executable_sha256)
        };
        let save_trial = |record: &TrialRecord| {
            if is_refresh {
                self.cache.record_refresh_trial(sha, record)
            } else {
                self.cache.record_trial(sha, record)
            }
        };
        // Interleaving closed: resolve foreground priority and check for
        // cancellation/shutdown before incrementing and persisting `attempts`
        // so an early `Stop::Interrupted` never leaks a phantom attempt onto
        // disk toward `ATTEMPTS`.
        let foreground = {
            let mut state = self.state();
            let reason = self.uninterrupted(&mut state, target)?.build.job.reason;
            matches!(reason, Reason::Launch { .. })
        };
        let log = dir.join("trial.log");
        let errors = new_file(&log).map_err(io("cannot create the trial log"))?;
        // Counted before it runs: a trial that takes this process or the whole
        // computer down must not come back forever. Cover the entire lifetime
        // through PUBLISH_LOCK acquisition and refresh promotion so any
        // `Stop::Interrupted` rolls back the persisted attempt cleanly.
        record.attempts += 1;
        save_trial(&record).map_err(io(WHAT))?;
        let outcome: Result<Option<CacheIdentity>, Stop> = (|| {
            let play = |native| {
                self.play_out_of_sight(
                    engine,
                    target,
                    image,
                    &executable,
                    native,
                    foreground,
                    &errors,
                )
            };
            let verdict =
                play(true).and_then(|native| aot_trial::judge(native, || play(false)))?;
            match verdict {
                Verdict::Passed { fields, flat } => {
                    record.passed = Some(Passed { fields, flat });
                    let _ = std::fs::remove_file(log);
                    if is_refresh {
                        let _publishing = self.lock(target, sha, PUBLISH_LOCK)?;
                        // Same interleaving closure as `compile`: never promote a
                        // refresh build after cancellation/shutdown reached it.
                        let mut state = self.state();
                        self.advance(&mut state);
                        self.uninterrupted(&mut state, target)?;
                        self.cache
                            .promote_refresh(sha, &record)
                            .map_err(io("cannot promote upgraded native build"))?;
                        drop(state);
                    } else {
                        // First: once it is recorded, another process may start the
                        // game, and this one may end.
                        save_trial(&record).map_err(io(WHAT))?;
                    }
                    println!(
                        "[fn64-shell] the native build of {} played its first {fields} fields{}",
                        target.display_label(),
                        if flat { ", without a picture yet" } else { "" }
                    );
                    Ok(Some(built_identity))
                }
                Verdict::Refused(reason) => {
                    if is_refresh {
                        let _ = self.cache.clear_refresh(sha);
                    } else {
                        record.refused = Some(reason.clone());
                        save_trial(&record).map_err(io(WHAT))?;
                    }
                    Err(Stop::Rejected {
                        reason,
                        identity: built_identity,
                    })
                }
                Verdict::Undecided(reason) if record.attempts >= aot_trial::ATTEMPTS => {
                    let reason = format!("{reason}, {} times in a row", record.attempts);
                    if is_refresh {
                        let _ = self.cache.clear_refresh(sha);
                    } else {
                        record.refused = Some(reason.clone());
                        save_trial(&record).map_err(io(WHAT))?;
                    }
                    Err(Stop::Rejected {
                        reason,
                        identity: built_identity,
                    })
                }
                Verdict::Undecided(reason) => Err(Stop::Failed(format!(
                    "{reason}; fn64 will try it again later"
                ))),
            }
        })();
        if matches!(outcome, Err(Stop::Interrupted)) {
            record.attempts = record.attempts.saturating_sub(1);
            record.passed = None;
            if let Err(error) = save_trial(&record) {
                eprintln!("[fn64-shell] {WHAT}: {error}");
            }
        }
        outcome
    }

    /// Play the first fields of `executable`, or of the same executable
    /// without its native code, with a profile of its own that is then removed.
    fn play_out_of_sight(
        self: &Arc<Self>,
        engine: &Engine,
        target: &EffectiveRomSource,
        image: &RomImage,
        executable: &Path,
        native: bool,
        foreground: bool,
        log: &File,
    ) -> Result<Outcome, Stop> {
        const WHAT: &str = "cannot prepare a trial";
        let sha = &image.sha256;
        let staging = Staging::create(&self.cache.dir(sha)).map_err(io(WHAT))?;
        let copy = staging.0.join("rom.z64");
        std::fs::write(&copy, &image.bytes).map_err(io(WHAT))?;
        let profile = ProfilePaths::resolve(Some(&staging.0));
        profile.create_saves_dir().map_err(io(WHAT))?;
        // Where a Controller Pak is rescued to if the profile cannot take it.
        let temporary = staging.0.join("tmp");
        std::fs::create_dir(&temporary).map_err(io(WHAT))?;
        let log = log.try_clone().map_err(io(WHAT))?;
        let mut command = command_with_pace(executable, Pace::Full, foreground);
        command
            .args(["--trial-start", "--no-audio", PLAYERS_GAME_FLAG])
            .arg("--profile-dir")
            .arg(&staging.0)
            .arg("--rom")
            .arg(&copy)
            .current_dir(&staging.0);
        if !native {
            command.arg("--no-native");
        }
        // Each is a setting of its own, and some name files to write.
        for (name, _) in std::env::vars_os() {
            if name == "ROM" || name.to_string_lossy().starts_with("FN64_") {
                command.env_remove(name);
            }
        }
        command.env("TMPDIR", &temporary);
        #[cfg(windows)]
        command.env("TEMP", &temporary).env("TMP", &temporary);
        let mut observer = aot_trial::TrialObserver::default();
        let patience = Some(engine.trial_patience);
        let (status, stalled) = self.supervise(target, command, log, patience, |line| {
            let progress = Progress::parse(line);
            if let Some(progress) = progress {
                observer.observe(progress);
            }
            progress.is_some()
        })?;
        Ok(observer.finish(how_it_ended(status, stalled)))
    }

    fn compile(
        self: &Arc<Self>,
        engine: &Engine,
        target: &EffectiveRomSource,
        image: &RomImage,
        pace: Pace,
    ) -> Result<CacheIdentity, Stop> {
        let sha = &image.sha256;
        let dir = self.cache.dir(sha);
        remove_stagings(&dir).map_err(io("cannot clean the native cache folder"))?;
        let scratch = self
            .cache
            .prepare_scratch(sha)
            .map_err(io("cannot create the build scratch folder"))?;
        engine.check_space(&dir)?;
        let staging = Staging::create(&dir).map_err(io("cannot create a staging folder"))?;
        let out = staging.0.join(native_executable_name("game"));
        let staged_rom = staging.0.join("rom.z64");
        std::fs::write(&staged_rom, &image.bytes).map_err(io("cannot stage the ROM"))?;
        let log = dir.join("build.log");
        let stderr = new_file(&log).map_err(io("cannot create the build log"))?;
        let expected_identity = self.cache.identity_for(sha);
        let observed_dir = self.cache.observed_dir(sha);
        let observed_store = (expected_identity.observed_plan_digest.0.is_some()
            && observed_dir.join("plan.json").is_file())
        .then_some(observed_dir.as_path());
        let (jobs, foreground) = {
            let mut state = self.state();
            let running = self.uninterrupted(&mut state, target)?;
            (running.compiler_jobs, running.foreground_process)
        };
        let command = engine.command(
            &expected_identity,
            &staged_rom,
            &out,
            &scratch,
            observed_store,
            jobs,
            pace,
            foreground,
        );

        let compile_started = Instant::now();
        let mut compiling_started: Option<Instant> = None;
        let mut last = None;
        let (status, _) = self.supervise(target, command, stderr, None, |line| {
            match BuildLine::parse(line) {
                Some(BuildLine::Compiling) => {
                    compiling_started.get_or_insert_with(Instant::now);
                    self.progress(target, Phase::Compiling);
                }
                Some(BuildLine::Linking) => {
                    compiling_started.get_or_insert_with(Instant::now);
                    self.progress(target, Phase::Linking);
                }
                Some(BuildLine::Finished(record)) => last = Some(record),
                None => {}
            }
            true
        })?;
        let compile_finished = Instant::now();
        match last {
            Some(BuildRecord::Built {
                rom_sha256,
                identity,
                dirty,
                build_secs,
                phase_timings,
            }) if status.success() => {
                if rom_sha256 != *sha {
                    return Err(Stop::Rejected {
                        reason: format!("the compiler built {rom_sha256}, not this ROM ({sha})"),
                        identity: expected_identity,
                    });
                }
                let observed_matches = identity.observed_plan_digest
                    == expected_identity.observed_plan_digest
                    || (observed_store.is_some()
                        && identity.observed_plan_digest
                            == self.cache.observed_plan_digest_for(sha));
                if !identity.matches_engine(&expected_identity)
                    || !observed_matches
                    || dirty != "false"
                {
                    return Err(Stop::Rejected {
                        reason: format!(
                            "the compiler is not this engine's: it reports {identity:?}, dirty {dirty}"
                        ),
                        identity: expected_identity,
                    });
                }
                const WHAT: &str = "cannot store the native game";
                let built_identity = identity;
                let measured_timings = BuildPhaseTimings {
                    discover_secs: phase_timings
                        .as_ref()
                        .and_then(|t| t.discover_secs)
                        .or_else(|| {
                            compiling_started.map(|t| {
                                t.saturating_duration_since(compile_started).as_secs_f64()
                            })
                        }),
                    compile_secs: phase_timings
                        .as_ref()
                        .and_then(|t| t.compile_secs)
                        .or_else(|| {
                            compiling_started.map(|t| {
                                compile_finished.saturating_duration_since(t).as_secs_f64()
                            })
                        }),
                    total_secs: phase_timings.as_ref().and_then(|t| t.total_secs).or_else(|| {
                        Some(
                            compile_finished
                                .saturating_duration_since(compile_started)
                                .as_secs_f64(),
                        )
                    }),
                };
                self.cache
                    .stage_with_provenance(
                        &out,
                        built_identity.clone(),
                        build_secs,
                        Some(measured_timings),
                        image.provenance.clone(),
                    )
                    .map_err(io(WHAT))?;
                let failure = self.cache.read_failure(sha);
                let stage_as_refresh = self
                    .cache
                    .has_working_native(sha, &built_identity, failure.as_ref())
                    .is_some_and(|active| {
                        active.identity.observed_plan_digest != built_identity.observed_plan_digest
                    });
                if stage_as_refresh {
                    // N2: Keep the active working native build intact while the
                    // upgraded candidate waits for its out-of-sight trial.
                    let mut state = self.state();
                    self.advance(&mut state);
                    self.uninterrupted(&mut state, target)?;
                    self.cache.commit_refresh(sha, &out).map_err(io(WHAT))?;
                    drop(state);
                } else {
                    let _publishing = self.lock(target, sha, PUBLISH_LOCK)?;
                    // The interleaving closed here: the build is cancelled while it
                    // waits for a launch to let go of that lock. No cancellation
                    // fits between this look and the renames, which take the mutex
                    // only for as long as two renames do.
                    let mut state = self.state();
                    self.advance(&mut state);
                    self.uninterrupted(&mut state, target)?;
                    self.cache.commit(sha, &out).map_err(io(WHAT))?;
                    drop(state);
                }
                println!(
                    "[fn64-shell] compiled {} natively in {build_secs:.1}s",
                    target.display_label()
                );
                Ok(built_identity)
            }
            Some(BuildRecord::Refused { reason }) => Err(Stop::Rejected {
                reason: format!("not supported yet ({})", reason.replace('_', " ")),
                identity: expected_identity,
            }),
            last => {
                if status.code().is_none() || last == Some(BuildRecord::Interrupted) {
                    return Err(Stop::Failed("the system stopped the compiler".to_owned()));
                }
                // It may have filled the disk itself.
                engine.check_space(&dir)?;
                Err(Stop::Rejected {
                    reason: format!("compiler error, see {}", log.display()),
                    identity: expected_identity,
                })
            }
        }
    }
}

fn how_it_ended(status: ExitStatus, stalled: bool) -> End {
    if stalled {
        return End::Stalled;
    }
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        // What others send. A crash is SIGABRT, SIGSEGV and the like.
        if [libc::SIGKILL, libc::SIGTERM, libc::SIGINT, libc::SIGHUP].contains(&signal) {
            return End::Killed;
        }
    }
    if status.success() {
        End::Success
    } else {
        End::Failure
    }
}

fn io(what: &'static str) -> impl Fn(std::io::Error) -> String {
    move |error| format!("{what}: {error}")
}

fn spawn(name: &str, work: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(work)
        .map(drop)
        .inspect_err(|error| eprintln!("[fn64-shell] cannot start {name}: {error}"))
}

#[derive(Debug, PartialEq)]
enum BuildRecord {
    Built {
        rom_sha256: String,
        identity: Identity,
        dirty: String,
        build_secs: f64,
        phase_timings: Option<BuildPhaseTimings>,
    },
    Refused {
        reason: String,
    },
    /// Something ended a compiler it ran.
    Interrupted,
    Error,
}

#[derive(Debug, PartialEq)]
enum BuildLine {
    Compiling,
    Linking,
    Finished(BuildRecord),
}

impl BuildLine {
    /// One stdout line of `build-aot-probe --progress`.
    fn parse(line: &str) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_str(line).ok()?;
        // What an older builder does not report cannot match either.
        let text = |key: &str| value[key].as_str().unwrap_or_default().to_owned();
        match value["schema"].as_str()? {
            "fn64.aot-probe.stage.v1" => match value["stage"].as_str() {
                Some("compiling") => Some(Self::Compiling),
                Some("linking") => Some(Self::Linking),
                _ => None,
            },
            "fn64.aot-probe.build.v1" => Some(Self::Finished(match value["status"].as_str()? {
                "built" => {
                    let parsed_timings = BuildPhaseTimings {
                        discover_secs: value.get("discover_secs").and_then(|v| v.as_f64()),
                        compile_secs: value.get("compile_secs").and_then(|v| v.as_f64()),
                        total_secs: value.get("total_secs").and_then(|v| v.as_f64()),
                    };
                    BuildRecord::Built {
                        rom_sha256: text("rom_sha256"),
                        identity: CacheIdentity {
                            timing_revision: if value.get("timing_revision").is_none() {
                                legacy_timing()
                            } else {
                                text("timing_revision")
                            },
                            engine_revision: text("fn64_sha"),
                            profile: text("profile"),
                            overlays: text("overlay_policy"),
                            capture_policy: value
                                .get("capture")
                                .and_then(|v| v.as_str())
                                .map(CapturePolicy::parse_builder_stamp)
                                .unwrap_or_default(),
                            observed_plan_digest: ObservedPlanDigest(
                                value
                                    .get("observed_plan_digest")
                                    .and_then(|v| v.as_str())
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_owned),
                            ),
                        },
                        dirty: text("dirty"),
                        build_secs: value["build_secs"].as_f64()?,
                        phase_timings: (!parsed_timings.is_empty()).then_some(parsed_timings),
                    }
                }
                "refused" => BuildRecord::Refused {
                    reason: value["refusal"]["reason"].as_str()?.to_owned(),
                },
                "interrupted" => BuildRecord::Interrupted,
                _ => BuildRecord::Error,
            })),
            _ => None,
        }
    }
}

/// A build's private folder, removed however the build ends.
struct Staging(PathBuf);

impl Staging {
    fn create(dir: &Path) -> std::io::Result<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let name = format!(
            "{STAGING_PREFIX}{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let path = dir.join(name);
        private_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Create one folder only this user can read. Fails if anything is there.
fn private_dir(path: &Path) -> std::io::Result<()> {
    #[allow(unused_mut)] // Only Unix has a mode to set.
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

/// Native builds for the games on the shelf, and the known phase of each.
///
/// Dropping it, or calling [`Self::shutdown`], kills running builds: the
/// caller is about to replace the process with a game that wants the CPU.
/// Their finished shards stay for the next manager to pick up.
pub struct AotManager {
    shared: Arc<Shared>,
}

impl AotManager {
    /// `config_file` holds the switch for automatic builds and `play` is what
    /// this process itself runs. `notify` runs on a worker thread whenever a
    /// phase changes.
    pub fn new(
        paths: &ProfilePaths,
        config_file: Option<PathBuf>,
        beside_game: BesideGame,
        play: Play,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let engine = open_engine(paths);
        let revision = engine_revision().unwrap_or_default();
        let cache = Cache::new(paths.aot_cache_dir(), revision);
        let profile = ProfileState::new(paths, config_file);
        Self::with_engine_and_paths(
            cache,
            paths.clone(),
            engine,
            profile,
            beside_game,
            play,
            notify,
        )
    }

    #[cfg(test)]
    fn with_engine(
        cache: Cache,
        engine: Result<Engine, String>,
        profile: ProfileState,
        beside_game: BesideGame,
        play: Play,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let outer_paths = ProfilePaths::resolve(cache.root.parent());
        Self::with_engine_and_paths(
            cache,
            outer_paths,
            engine,
            profile,
            beside_game,
            play,
            notify,
        )
    }

    fn with_engine_and_paths(
        cache: Cache,
        outer_paths: ProfilePaths,
        engine: Result<Engine, String>,
        profile: ProfileState,
        beside_game: BesideGame,
        play: Play,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let cores = std::thread::available_parallelism().map_or(4, usize::from);
        Self::with_engine_paths_and_cores(
            cache,
            outer_paths,
            engine,
            profile,
            beside_game,
            play,
            cores,
            notify,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn with_engine_paths_and_cores(
        cache: Cache,
        outer_paths: ProfilePaths,
        engine: Result<Engine, String>,
        profile: ProfileState,
        beside_game: BesideGame,
        play: Play,
        cores: usize,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let shared = Shared {
            state: Mutex::new(State {
                automatic: profile.automatic().unwrap_or_default(),
                play_while_building: profile
                    .play_while_building()
                    .unwrap_or(crate::cli::NativeKnobs::default().play_while_building),
                concurrency: profile
                    .build_concurrency()
                    .unwrap_or(crate::cli::NativeKnobs::default().concurrency),
                play,
                ..State::default()
            }),
            changed: Condvar::new(),
            notify: Box::new(notify),
            cache,
            outer_paths,
            engine: std::sync::RwLock::new(engine),
            profile,
            beside_game,
            cores: cores.max(1),
            #[cfg(test)]
            prewarm_scan_active: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            prewarm_scan_peak: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            prewarm_scan_total: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            prewarm_scan_hook: Mutex::new(None),
            #[cfg(test)]
            shelf_scan_hook: Mutex::new(None),
            #[cfg(test)]
            prewarm_worker_retire_hook: Mutex::new(None),
            #[cfg(test)]
            lock_wait_hook: Mutex::new(None),
        };
        let manager = Self {
            shared: Arc::new(shared),
        };
        manager.refresh_cache_footprint_soon();
        manager
    }

    #[cfg(test)]
    pub(crate) fn new_with_revision_for_test(
        paths: &ProfilePaths,
        revision: &str,
        beside_game: BesideGame,
        play: Play,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let engine = Engine::open(&paths.aot_engine_dir(), revision);
        let cache = Cache::new(paths.aot_cache_dir(), revision);
        let profile = ProfileState::new(paths, None);
        Self::with_engine_and_paths(
            cache,
            paths.clone(),
            engine,
            profile,
            beside_game,
            play,
            notify,
        )
    }

    /// Re-probe the local Layer 1 engine and Layer 2 toolchain without
    /// restarting the app, hot-activating Native AOT compilation immediately
    /// once verified.
    pub fn reprobe_engine(&self) -> Result<(), String> {
        let next = open_engine(&self.shared.outer_paths);
        self.apply_reprobed_engine(next)
    }

    #[cfg(test)]
    pub(crate) fn reprobe_engine_with_probe(
        &self,
        revision: &str,
        probe: &dyn setup_plan::EnvProbe,
    ) -> Result<(), String> {
        let dir = self.shared.outer_paths.aot_engine_dir().join(revision);
        let next = Engine::open_dir_with_probe(dir, revision, probe);
        self.apply_reprobed_engine(next)
    }

    fn apply_reprobed_engine(&self, next: Result<Engine, String>) -> Result<(), String> {
        let result = next.as_ref().map(|_| ()).map_err(Clone::clone);
        {
            let mut guard = self.shared.engine.write().unwrap_or_else(|e| e.into_inner());
            *guard = next;
        }
        let free = self.shared.probe_free_space();
        let mut state = self.shared.state();
        state.free_space_bytes = free;
        if result.is_ok() {
            self.shared.advance(&mut state);
        }
        drop(state);
        self.shared.changed.notify_all();
        (self.shared.notify)();
        result
    }

    /// Why nothing can be compiled, if so.
    pub fn unavailable(&self) -> Option<String> {
        self.shared
            .engine
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .err()
            .cloned()
    }

    /// Plain-English 1-line note explaining why this build cannot compile
    /// native executables (suitable for Library and Quick Drawer copy).
    pub fn unavailable_player_note(&self) -> Option<&'static str> {
        if self.unavailable().is_none() {
            return None;
        }
        if engine_revision().is_none() {
            Some(fn64_ui::couch::PORTABLE_PREVIEW_ENGINE_NOTE)
        } else {
            Some("Compatibility fallback only on this machine (no native compiler bundled or found)")
        }
    }

    /// The player's setting; `None` if there is no engine to apply it to.
    pub fn automatic(&self) -> Option<bool> {
        self.unavailable()
            .is_none()
            .then(|| self.shared.state().automatic)
    }

    /// Persistent opt-in play-now preference (`[native] play-while-building`);
    /// `None` if there is no local native engine.
    pub fn play_while_building(&self) -> Option<bool> {
        self.unavailable()
            .is_none()
            .then(|| self.shared.state().play_while_building)
    }

    /// Persist `[native] play-while-building` in `fn64.toml` and notify all
    /// views. Refuses malformed `fn64.toml` without changing state.
    pub fn set_play_while_building(&self, on: bool) -> std::io::Result<()> {
        self.shared.profile.set_play_while_building(on)?;
        self.update(|state| state.play_while_building = on);
        Ok(())
    }

    /// Active bounded build concurrency preference (`Auto` / `1` / `2`).
    #[cfg(test)]
    pub fn concurrency(&self) -> BuildConcurrency {
        self.shared.state().concurrency
    }

    /// Effective concurrent build slot limit (`1` or `2`) for the active
    /// concurrency preference and host logical core count.
    #[cfg(test)]
    pub fn effective_concurrency(&self) -> usize {
        let state = self.shared.state();
        self.shared.effective_slots(&state)
    }

    /// Persist `[native] concurrency` in `fn64.toml` and immediately replan
    /// active/queued slots across all views.
    pub fn set_concurrency(&self, concurrency: BuildConcurrency) -> std::io::Result<()> {
        self.shared.profile.set_build_concurrency(concurrency)?;
        self.update(|state| state.concurrency = concurrency);
        Ok(())
    }

    /// Move waiting `target` to the very top of the non-launch build queue.
    pub fn move_to_top(&self, target: &EffectiveRomSource) -> bool {
        let mut moved = false;
        self.update(|state| {
            moved = state.reorder_waiting(target, QueueMove::Top);
        });
        moved
    }

    /// Move waiting `target` up one position in the build queue.
    pub fn move_up(&self, target: &EffectiveRomSource) -> bool {
        let mut moved = false;
        self.update(|state| {
            moved = state.reorder_waiting(target, QueueMove::Up);
        });
        moved
    }

    /// Move waiting `target` down one position in the build queue.
    pub fn move_down(&self, target: &EffectiveRomSource) -> bool {
        let mut moved = false;
        self.update(|state| {
            moved = state.reorder_waiting(target, QueueMove::Down);
        });
        moved
    }

    /// Convenience [`Self::move_to_top`] for a base ROM path.
    pub fn move_rom_to_top(&self, rom: &Path) -> bool {
        self.move_to_top(&EffectiveRomSource::BaseRom(rom.to_path_buf()))
    }

    /// Convenience [`Self::move_up`] for a base ROM path.
    pub fn move_rom_up(&self, rom: &Path) -> bool {
        self.move_up(&EffectiveRomSource::BaseRom(rom.to_path_buf()))
    }

    /// Convenience [`Self::move_down`] for a base ROM path.
    pub fn move_rom_down(&self, rom: &Path) -> bool {
        self.move_down(&EffectiveRomSource::BaseRom(rom.to_path_buf()))
    }

    /// Atomically clear all waiting queued jobs, pending pre-warm scans, and
    /// cancel all non-launch active background builds without requeuing.
    pub fn cancel_all(&self) -> usize {
        let mut cancelled = 0usize;
        self.update(|state| {
            state.cancel_all_epoch = state.cancel_all_epoch.wrapping_add(1);
            let current_epoch = state.cancel_all_epoch;
            let launch_targets: HashSet<EffectiveRomSource> = state
                .running
                .iter()
                .filter(|r| !r.cancelled && matches!(r.build.job.reason, Reason::Launch { .. }))
                .map(|r| r.build.job.key.clone())
                .chain(
                    state
                        .waiting
                        .iter()
                        .filter(|j| matches!(j.reason, Reason::Launch { .. }))
                        .map(|j| j.key.clone()),
                )
                .collect();
            state.fresh_intent_epoch.clear();
            for target in launch_targets {
                state.fresh_intent_epoch.insert(target, current_epoch);
            }
            let queued_scans: Vec<EffectiveRomSource> =
                state.prewarm_scan_queue.drain(..).collect();
            state.prewarm_scan_queued.clear();
            let in_flight_scans: Vec<EffectiveRomSource> =
                state.prewarm_scan_in_flight.keys().cloned().collect();
            for target in queued_scans.into_iter().chain(in_flight_scans) {
                state.cancelled_prewarms.insert(target.clone());
                state.auto_suppressed.insert(target);
            }
            // Suppress automatic re-enqueue for every shelf/active target until
            // an explicit user build request or deliberate fresh reimport.
            if let Some(active) = state.active_target.clone() {
                let is_launch = state
                    .running
                    .iter()
                    .any(|r| {
                        !r.cancelled
                            && r.build.job.key == active
                            && matches!(r.build.job.reason, Reason::Launch { .. })
                    })
                    || state
                        .waiting
                        .iter()
                        .any(|j| j.key == active && matches!(j.reason, Reason::Launch { .. }));
                if !is_launch {
                    state.auto_suppressed.insert(active);
                }
            }
            let shelf_targets: Vec<EffectiveRomSource> = state
                .shelf
                .iter()
                .map(|game| EffectiveRomSource::BaseRom(game.path.clone()))
                .collect();
            for target in shelf_targets {
                let is_launch = state
                    .running
                    .iter()
                    .any(|r| {
                        !r.cancelled
                            && r.build.job.key == target
                            && matches!(r.build.job.reason, Reason::Launch { .. })
                    })
                    || state
                        .waiting
                        .iter()
                        .any(|j| j.key == target && matches!(j.reason, Reason::Launch { .. }));
                if !is_launch {
                    state.auto_suppressed.insert(target);
                }
            }
            let mut to_stop: Vec<EffectiveRomSource> = Vec::new();
            let mut seen = HashSet::new();
            for run in &state.running {
                if !run.cancelled && !matches!(run.build.job.reason, Reason::Launch { .. }) {
                    if seen.insert(run.build.job.key.clone()) {
                        to_stop.push(run.build.job.key.clone());
                    }
                }
            }
            for job in &state.waiting {
                if !matches!(job.reason, Reason::Launch { .. }) {
                    if seen.insert(job.key.clone()) {
                        to_stop.push(job.key.clone());
                    }
                }
            }
            cancelled = to_stop.len();
            for target in to_stop {
                state.cancelled_prewarms.insert(target.clone());
                state.manual_waiting_order.remove(&target);
                state.stop(&target);
            }
        });
        cancelled
    }

    /// Ordered top-down snapshot of active builds, waiting jobs in exact
    /// execution order, concurrency preference, and CPU core budget.
    pub fn build_queue_snapshot(&self) -> BuildQueueSnapshot {
        let now = Instant::now();
        let mut state = self.shared.state();
        state.normalize_waiting();
        let concurrency = state.concurrency;
        let effective_slots = self.shared.effective_slots(&state);
        let logical_cores = self.shared.cores;
        let total_core_budget = aot_policy::default_shard_compile_jobs(logical_cores);
        let active: Vec<ActiveBuildItem> = state
            .running
            .iter()
            .filter(|run| !run.cancelled)
            .map(|run| {
                let phase = run.live_phase.clone();
                let elapsed = now.saturating_duration_since(run.started_at);
                let stage_elapsed = now.saturating_duration_since(run.stage_started_at);
                let (stage, progress_percent) =
                    stage_and_progress(&phase, run.build.job.work, stage_elapsed);
                ActiveBuildItem {
                    path: run.build.job.key.base_rom_path().to_path_buf(),
                    target: run.build.job.key.clone(),
                    phase,
                    stage,
                    work: run.build.job.work,
                    reason: run.build.job.reason,
                    pace: run.build.pace,
                    elapsed,
                    progress_percent,
                    compiler_jobs: run.compiler_jobs,
                }
            })
            .collect();
        let waiting: Vec<WaitingBuildItem> = state
            .waiting
            .iter()
            .enumerate()
            .map(|(index, job)| {
                let phase = state
                    .phases
                    .get(&job.key)
                    .cloned()
                    .unwrap_or_else(|| Phase::waiting_for(job.work));
                WaitingBuildItem {
                    path: job.key.base_rom_path().to_path_buf(),
                    target: job.key.clone(),
                    phase,
                    work: job.work,
                    reason: job.reason,
                    position: index + 1,
                    can_reorder: !matches!(job.reason, Reason::Launch { .. }),
                }
            })
            .collect();
        let per_slot_core_budget = aot_policy::compiler_jobs(
            logical_cores,
            effective_slots,
            Reason::Requested,
            Pace::Full,
        );
        BuildQueueSnapshot {
            active,
            waiting,
            concurrency,
            effective_slots,
            logical_cores,
            total_core_budget,
            per_slot_core_budget,
        }
    }

    /// Retry a failed or unbuilt game's native build explicitly.
    pub fn retry(&self, rom: PathBuf) {
        self.request([rom]);
    }

    /// Refresh cache byte footprint and free disk space off the UI thread.
    pub fn refresh_cache_footprint_soon(&self) {
        let shared = Arc::clone(&self.shared);
        let _ = spawn("fn64-aot-footprint", move || {
            let (total, entries) = shared.cache.footprint();
            let free = shared.probe_free_space();
            let mut state = shared.state();
            state.cache_total_bytes = total;
            state.cache_entry_count = entries;
            if free.is_some() {
                state.free_space_bytes = free;
            }
            drop(state);
            (shared.notify)();
        });
    }

    /// Non-blocking snapshot of the Native Build Center (queue, trial results,
    /// failure reasons, cache footprint, engine readiness, and active play lock
    /// posture). Performs zero disk I/O on the caller's thread.
    pub fn build_center_report(&self) -> BuildCenterReport {
        let now = Instant::now();
        let mut state = self.shared.state();
        state.normalize_waiting();
        let automatic = self.unavailable().is_none().then_some(state.automatic);
        let play_while_building = self
            .unavailable()
            .is_none()
            .then_some(state.play_while_building);
        let concurrency = state.concurrency;
        let effective_slots = self.shared.effective_slots(&state);
        let total_core_budget = aot_policy::default_shard_compile_jobs(self.shared.cores);
        let per_slot_core_budget = aot_policy::compiler_jobs(
            self.shared.cores,
            effective_slots,
            Reason::Requested,
            Pace::Full,
        );
        let engine = self.shared.engine_readiness(state.free_space_bytes);

        let mut queue: Vec<QueueEntry> = state
            .running
            .iter()
            .filter(|run| !run.cancelled)
            .map(|run| QueueEntry {
                path: run.build.job.key.base_rom_path().to_path_buf(),
                work: run.build.job.work,
                reason: run.build.job.reason,
                running: true,
                pace: Some(run.build.pace),
                elapsed: Some(now.saturating_duration_since(run.started_at)),
            })
            .collect();
        queue.extend(state.waiting.iter().map(|job| QueueEntry {
            path: job.key.base_rom_path().to_path_buf(),
            work: job.work,
            reason: job.reason,
            running: false,
            pace: None,
            elapsed: None,
        }));

        let mut seen = HashSet::new();
        let mut ordered_targets: Vec<EffectiveRomSource> = Vec::new();
        for run in state.running.iter().filter(|run| !run.cancelled) {
            if seen.insert(run.build.job.key.clone()) {
                ordered_targets.push(run.build.job.key.clone());
            }
        }
        for job in &state.waiting {
            if seen.insert(job.key.clone()) {
                ordered_targets.push(job.key.clone());
            }
        }
        for shelved in &state.shelf {
            let key = EffectiveRomSource::BaseRom(shelved.path.clone());
            if seen.insert(key.clone()) {
                ordered_targets.push(key);
            }
        }
        let mut extras: Vec<EffectiveRomSource> = state
            .phases
            .keys()
            .filter(|key| !seen.contains(*key))
            .cloned()
            .collect();
        extras.sort_by_key(EffectiveRomSource::display_label);
        ordered_targets.extend(extras);

        let games: Vec<GameBuildReport> = ordered_targets
            .into_iter()
            .filter_map(|key| {
                let phase = state.phases.get(&key)?.clone();
                let meta = state.meta.get(&key).cloned().unwrap_or_default();
                let active_elapsed = state
                    .running
                    .iter()
                    .find(|run| !run.cancelled && run.build.job.key == key)
                    .map(|run| now.saturating_duration_since(run.started_at));
                let failure_reason = match &phase {
                    Phase::Failed(reason) => Some(reason.clone()),
                    _ => meta.failure_reason,
                };
                Some(GameBuildReport {
                    crashed_early: state.early_crashes.contains(&key),
                    path: key.base_rom_path().to_path_buf(),
                    phase,
                    trial: meta.trial,
                    failure_reason,
                    build_secs: meta.build_secs,
                    active_elapsed,
                    cache_bytes: meta.cache_bytes,
                })
            })
            .collect();

        BuildCenterReport {
            automatic,
            play_while_building,
            concurrency,
            effective_slots,
            total_core_budget,
            per_slot_core_budget,
            beside_game: self.shared.beside_game,
            profile_play: state.profile_play.max(state.play),
            engine,
            cache_total_bytes: state.cache_total_bytes,
            cache_entry_count: state.cache_entry_count,
            queue,
            games,
        }
    }

    /// Whether this process can run builds nobody asked for.
    pub fn may_build_automatically(&self) -> bool {
        let state = self.shared.state();
        self.unavailable().is_none()
            && aot_policy::automatic_may_run(self.shared.rules(&state), state.play)
    }

    fn update(&self, change: impl FnOnce(&mut State)) {
        let mut state = self.shared.state();
        change(&mut state);
        self.shared.advance(&mut state);
        drop(state);
        (self.shared.notify)();
    }

    /// Turn builds nobody asked for on or off, in every window of the profile.
    /// Off kills the running ones. If it cannot be saved, nothing changes.
    pub fn set_automatic(&self, on: bool) -> std::io::Result<()> {
        self.shared.profile.set_automatic(on)?;
        self.update(|_| {});
        Ok(())
    }

    /// Say what this process now runs as a child.
    pub fn set_play(&self, play: Play) {
        if self.shared.state().play == play {
            return;
        }
        // Before this window's own builds stop, so the others' stop with them.
        let lease = (play == Play::Match).then(|| self.shared.profile.enter(play));
        let lease = lease.and_then(|lease| {
            let report = |error: &_| {
                eprintln!("[fn64-shell] other fn64 windows cannot see this match: {error}");
            };
            lease.inspect_err(report).ok()
        });
        self.update(|state| (state.play, state.match_lease) = (play, lease));
    }

    /// Build a game this profile just closed, and return once that is over.
    /// Another game, whatever `beside-game` says, a match, the switch or
    /// [`Self::stop`] ends it for good.
    #[cfg(test)]
    pub fn finish(&self, rom: PathBuf) {
        self.finish_target(EffectiveRomSource::BaseRom(rom));
    }

    /// [`Self::finish`] for any [`EffectiveRomSource`] (base ROM, soft-patched
    /// ROM, or approved mod profile).
    pub fn finish_target(&self, target: EffectiveRomSource) {
        let mut state = self.shared.state();
        state.finishing = true;
        state.swept = true; // The home window tidies up.
        drop(state);
        match target {
            EffectiveRomSource::BaseRom(rom) => {
                self.shelve(vec![Shelved {
                    path: rom,
                    source: Source::Played,
                }]);
            }
            other => {
                self.shelve_with_active_target(Vec::new(), Some(other));
            }
        }
        let mut state = self.shared.state();
        while state.working() {
            state = self
                .shared
                .changed
                .wait_timeout(state, PLAY_POLL)
                .expect("a native build worker panicked")
                .0;
        }
        drop(state);
        self.shutdown();
    }

    /// Stop building `rom`, whichever window or process of the profile does
    /// it. This one then leaves it alone until it is asked for.
    pub fn stop(&self, rom: &Path) {
        self.stop_target(&EffectiveRomSource::BaseRom(rom.to_path_buf()));
    }

    /// [`Self::stop`] for any [`EffectiveRomSource`]. Cancels any live or waiting
    /// build/trial (including background refresh builds on an already-`Ready`
    /// game) while preserving any working cached executable and `Phase::Ready`.
    pub fn stop_target(&self, target: &EffectiveRomSource) {
        self.update(|state| {
            let has_queue_job = state.live(target).is_some()
                || state.waiting.iter().any(|job| &job.key == target)
                || state.prewarm_scan_queued.contains(target)
                || state.prewarm_scan_in_flight.contains_key(target);
            if has_queue_job || !state.phases.get(target).is_some_and(Phase::is_ready) {
                state.cancelled_prewarms.insert(target.clone());
                if state.prewarm_scan_queued.remove(target) {
                    state.prewarm_scan_queue.retain(|queued| queued != target);
                }
                state.stop(target);
            }
            state.stops += 1;
        });
        let (shared, owned) = (Arc::clone(&self.shared), target.clone());
        let stop = spawn("fn64-aot-stop", move || {
            let asked = RomImage::read_target(&owned, &shared.outer_paths).and_then(|img| {
                let asked = shared.cache.ask_to_stop(&img.sha256);
                asked.map_err(|error| error.to_string())
            });
            if let Err(error) = asked {
                eprintln!("[fn64-shell] cannot stop another window's native build: {error}");
            }
            shared.state().stops -= 1;
            shared.changed.notify_all();
        });
        // Reported by `spawn`.
        if stop.is_err() {
            self.shared.state().stops -= 1;
        }
    }

    /// Learn, off this thread, where the games on the shelf stand, and build
    /// those the policy picks. Without a compiler, only the builds that can
    /// start get a phase.
    pub fn shelve(&self, shelf: Vec<Shelved>) {
        self.shelve_with_active_target(shelf, None);
    }

    /// [`Self::shelve`] plus an optional active non-shelf target (soft-patched
    /// or mod-profiled ROM) to track and build automatically without adding it
    /// to the persistent shelf.
    pub fn shelve_with_active_target(
        &self,
        shelf: Vec<Shelved>,
        active_target: Option<EffectiveRomSource>,
    ) {
        let compiles = self.unavailable().is_none();
        // A build outlives its compiler, and the player can still switch it.
        if !compiles && !self.shared.cache.has_any() {
            return;
        }
        let mut unknown = Vec::new();
        let mut sweep = false;
        let mut playing = false;
        let mut scan_epoch = 0u64;
        self.update(|state| {
            scan_epoch = state.cancel_all_epoch;
            if let Some(active) = &active_target {
                let known = if compiles {
                    state.phases.contains_key(active)
                } else {
                    state.standings.contains_key(active)
                };
                if !known {
                    unknown.push(active.clone());
                }
            }
            for game in &shelf {
                let key = EffectiveRomSource::BaseRom(game.path.clone());
                let known = if compiles {
                    state.phases.contains_key(&key)
                } else {
                    state.standings.contains_key(&key)
                };
                if !known {
                    unknown.push(key);
                }
            }
            playing = state.play != Play::Nothing;
            if compiles {
                state.active_target = active_target;
                state.shelf = shelf;
                state.prune_fresh_intent_epochs();
                sweep = !playing && !std::mem::replace(&mut state.swept, true);
            }
            state.scans += 1;
        });
        let shared = Arc::clone(&self.shared);
        let scan = spawn("fn64-aot-scan", move || {
            if playing {
                aot_guard::run_thread_in_background();
            }
            if sweep {
                if let Err(error) = shared.cache.sweep() {
                    eprintln!("[fn64-shell] cannot tidy the native cache: {error}");
                }
            }
            for target in unknown {
                if shared.state().closing {
                    break;
                }
                #[cfg(test)]
                {
                    let hook = shared
                        .shelf_scan_hook
                        .lock()
                        .expect("shelf_scan_hook poisoned")
                        .clone();
                    if let Some(hook) = hook {
                        hook(&target);
                    }
                }
                let (standing, crashed_early, meta) =
                    match RomImage::read_target(&target, &shared.outer_paths) {
                        Ok(img) => {
                            let (standing, crashed) = shared.cache.scan_standing(&img.sha256);
                            let meta = shared.cache.inspect_meta(&img.sha256);
                            (standing, crashed, meta)
                        }
                        Err(reason) => (
                            Standing::Failed(reason.clone()),
                            false,
                            GameCacheMeta {
                                failure_reason: Some(reason),
                                ..GameCacheMeta::default()
                            },
                        ),
                    };
                let mut state = shared.state();
                // Without a compiler there is nothing to say about the others.
                if compiles
                    || matches!(
                        standing,
                        Standing::Current
                            | Standing::RefreshObserved
                            | Standing::RefreshUntried
                            | Standing::Declined
                    )
                {
                    // Requested meanwhile: the build's phase is newer.
                    state
                        .phases
                        .entry(target.clone())
                        .or_insert_with(|| (&standing).into());
                }
                if crashed_early {
                    state.early_crashes.insert(target.clone());
                } else {
                    state.early_crashes.remove(&target);
                }
                state.meta.insert(target.clone(), meta);
                let in_flight = state
                    .running
                    .iter()
                    .any(|run| !run.cancelled && run.build.job.key == target)
                    || state.waiting.iter().any(|job| job.key == target);
                // Interleaving closed: a stale epoch-E shelf scan completing
                // AFTER `cancel_all()` (epoch E+1) and a fresh explicit
                // reimport/request that already finished to `Phase::Ready`
                // (leaving no in-flight prewarm or running/waiting job) must
                // not reinsert `auto_suppressed` and block later `replan()`
                // automatic refreshes.
                if state.cancel_all_epoch != scan_epoch
                    && !in_flight
                    && !state.prewarm_scan_queued.contains(&target)
                    && state.prewarm_scan_in_flight.get(&target).copied()
                        != Some(state.cancel_all_epoch)
                    && !state.has_fresh_intent_after_scan(&target, scan_epoch)
                {
                    state.auto_suppressed.insert(target.clone());
                }
                state.standings.entry(target).or_insert(standing);
                shared.advance(&mut state);
                drop(state);
                (shared.notify)();
            }
            let (total, entries) = shared.cache.footprint();
            let free = shared.probe_free_space();
            {
                let mut state = shared.state();
                state.cache_total_bytes = total;
                state.cache_entry_count = entries;
                if free.is_some() {
                    state.free_space_bytes = free;
                }
                state.scans -= 1;
            }
            (shared.notify)();
        });
        // Reported by `spawn`; the games stay without a status.
        if scan.is_err() {
            self.shared.state().scans -= 1;
        }
    }

    /// Build and try ROMs the player asked for, before any others. A failed ROM
    /// is retried.
    pub fn request(&self, roms: impl IntoIterator<Item = PathBuf>) {
        self.enqueue(
            roms.into_iter().map(EffectiveRomSource::BaseRom),
            Reason::Requested,
        );
    }

    /// [`Self::request`] for a single [`EffectiveRomSource`].
    pub fn request_target(&self, target: EffectiveRomSource) {
        self.enqueue([target], Reason::Requested);
    }

    /// Go on with what the player asked an earlier process for. A ROM that has
    /// failed since stays so until they ask again.
    pub fn resume(&self, roms: impl IntoIterator<Item = PathBuf>) {
        self.enqueue(
            roms.into_iter().map(EffectiveRomSource::BaseRom),
            Reason::Resumed,
        );
    }

    /// [`Self::resume`] for a single [`EffectiveRomSource`].
    pub fn resume_target(&self, target: EffectiveRomSource) {
        self.enqueue([target], Reason::Resumed);
    }

    /// Build and try `rom` before anything else, with every core: the player
    /// started it and waits. A failure stays one unless they ask for it `again`.
    #[cfg(test)]
    pub fn launch(&self, rom: PathBuf, again: bool) {
        self.launch_target(EffectiveRomSource::BaseRom(rom), again);
    }

    /// [`Self::launch`] for any [`EffectiveRomSource`].
    pub fn launch_target(&self, target: EffectiveRomSource, again: bool) {
        self.enqueue([target], Reason::Launch { again });
    }

    /// Schedule a low-priority, cancelable background pre-warm build (or trial)
    /// for a newly imported or downloaded ROM without blocking the caller.
    ///
    /// Respects the user's automatic-builds switch and gameplay yield policy,
    /// yields immediately to foreground `launch`/`request` builds, and skips
    /// ROMs that are already ready, declined, failed, or in flight.
    pub fn prewarm(&self, rom: PathBuf) {
        self.prewarm_targets([EffectiveRomSource::BaseRom(rom)]);
    }

    /// Schedule bounded, deduplicated background pre-warm scans/builds for a
    /// batch of newly imported ROMs without spawning unbounded scan threads.
    pub fn prewarm_batch(&self, roms: impl IntoIterator<Item = PathBuf>) {
        self.prewarm_targets(roms.into_iter().map(EffectiveRomSource::BaseRom));
    }

    /// Batched, deduplicated [`Self::prewarm`] for any [`EffectiveRomSource`]
    /// collection, using at most [`MAX_PREWARM_SCAN_WORKERS`] scan threads.
    pub fn prewarm_targets(&self, targets: impl IntoIterator<Item = EffectiveRomSource>) {
        if self.unavailable().is_some() {
            return;
        }
        let mut workers_to_spawn = 0usize;
        let mut playing = false;
        self.update(|state| {
            if state.closing || !state.automatic {
                return;
            }
            let mut seen_in_call = HashSet::new();
            let current_epoch = state.cancel_all_epoch;
            for target in targets {
                if !seen_in_call.insert(target.clone()) {
                    continue;
                }
                state.cancelled_prewarms.remove(&target);
                state.auto_suppressed.remove(&target);
                state.fresh_intent_epoch.insert(target.clone(), current_epoch);
                let in_flight = state
                    .running
                    .iter()
                    .any(|run| !run.cancelled && run.build.job.key == target)
                    || state.waiting.iter().any(|job| job.key == target);
                if in_flight {
                    continue;
                }
                if let Some(standing) = state.standings.get(&target).cloned() {
                    if let Some((work, reason)) = Work::after(&standing)
                        .zip(aot_policy::reason_to_build(Source::Added, &standing))
                    {
                        let order = (u64::MAX / 2).saturating_add(state.prewarm_seq);
                        state.prewarm_seq = state.prewarm_seq.saturating_add(1);
                        if !is_refresh_standing(&standing) {
                            state.phases.insert(target.clone(), Phase::waiting_for(work));
                        }
                        state.waiting.push(Job {
                            key: target,
                            work,
                            reason,
                            order,
                        });
                    }
                    continue;
                }
                if let Some(in_flight_epoch) = state.prewarm_scan_in_flight.get_mut(&target) {
                    // Refresh the in-flight scan's intent epoch so an explicit
                    // reimport after `cancel_all()` is admitted rather than
                    // re-suppressed when the in-flight scan finishes.
                    *in_flight_epoch = current_epoch;
                    continue;
                }
                if state.prewarm_scan_queued.insert(target.clone()) {
                    state.prewarm_scan_queue.push_back(target);
                }
            }
            let wanted = state
                .prewarm_scan_queue
                .len()
                .min(MAX_PREWARM_SCAN_WORKERS);
            if wanted > state.prewarm_scan_workers {
                workers_to_spawn = wanted - state.prewarm_scan_workers;
                state.prewarm_scan_workers += workers_to_spawn;
                state.scans += workers_to_spawn;
                playing = state.play != Play::Nothing;
            }
        });
        for _ in 0..workers_to_spawn {
            let shared = Arc::clone(&self.shared);
            let spawned = spawn("fn64-aot-prewarm-scan", move || {
                shared.run_prewarm_scan_worker(playing);
            });
            if spawned.is_err() {
                let mut state = self.shared.state();
                state.prewarm_scan_workers -= 1;
                state.scans -= 1;
                self.shared.changed.notify_all();
            }
        }
    }

    /// Atomically replace the shelf and cancel automatic/pre-warm builds (plus
    /// queued pre-warm scans) for ROMs removed from the shelf, without
    /// immediately requeuing them and without disturbing explicit foreground
    /// `launch` or `request` builds.
    pub fn cancel_prewarm_and_shelve(
        &self,
        removed: impl IntoIterator<Item = PathBuf>,
        shelf: Vec<Shelved>,
    ) {
        let compiles = self.unavailable().is_none();
        let remaining: HashSet<PathBuf> = shelf.iter().map(|game| game.path.clone()).collect();
        self.update(|state| {
            // Replace `state.shelf` before cancelling so `advance()` / `replan()`
            // cannot immediately requeue the removed ROMs.
            if compiles {
                state.shelf = shelf.clone();
            }
            for rom in removed {
                if remaining.contains(&rom) {
                    continue;
                }
                let target = EffectiveRomSource::BaseRom(rom);
                state.cancelled_prewarms.insert(target.clone());
                if state.prewarm_scan_queued.remove(&target) {
                    state.prewarm_scan_queue.retain(|queued| queued != &target);
                }
                let automatic_running = state
                    .live(&target)
                    .is_some_and(|run| run.build.job.reason.is_automatic());
                let automatic_waiting = state
                    .waiting
                    .iter()
                    .any(|job| job.key == target && job.reason.is_automatic());
                if automatic_running || automatic_waiting {
                    state.cancel(&target);
                }
            }
            state.prune_fresh_intent_epochs();
        });
        // Scan any still-unknown entries on the remaining shelf.
        self.shelve(shelf);
    }

    /// Cancel an automatic background pre-warm for `rom` without disturbing an
    /// explicit foreground `launch` or `request` build.
    #[cfg(test)]
    pub fn cancel_prewarm(&self, rom: &Path) {
        self.cancel_prewarm_target(&EffectiveRomSource::BaseRom(rom.to_path_buf()));
    }

    /// [`Self::cancel_prewarm`] for any [`EffectiveRomSource`].
    #[cfg(test)]
    pub fn cancel_prewarm_target(&self, target: &EffectiveRomSource) {
        self.update(|state| {
            state.cancelled_prewarms.insert(target.clone());
            if state.prewarm_scan_queued.remove(target) {
                state.prewarm_scan_queue.retain(|queued| queued != target);
            }
            if let EffectiveRomSource::BaseRom(rom) = target {
                state.shelf.retain(|game| &game.path != rom);
            }
            let automatic_running = state
                .live(target)
                .is_some_and(|run| run.build.job.reason.is_automatic());
            let automatic_waiting = state
                .waiting
                .iter()
                .any(|job| &job.key == target && job.reason.is_automatic());
            if automatic_running || automatic_waiting {
                state.cancel(target);
            }
            state.prune_fresh_intent_epochs();
        });
    }

    fn enqueue(&self, targets: impl IntoIterator<Item = EffectiveRomSource>, reason: Reason) {
        if self.unavailable().is_some() {
            return;
        }
        self.update(|state| {
            let current_epoch = state.cancel_all_epoch;
            for target in targets {
                state.auto_suppressed.remove(&target);
                state.cancelled_prewarms.remove(&target);
                state.fresh_intent_epoch.insert(target.clone(), current_epoch);
                if state.phases.get(&target).is_some_and(Phase::is_ready) {
                    continue;
                }
                let work = match state.standings.get(&target) {
                    Some(Standing::Untried) => Work::Trial,
                    // A failed or unknown one may turn out to need no build.
                    _ => Work::Build,
                };
                let order = state.requests;
                state.requests += 1;
                let known = match state.live(&target) {
                    Some(running) => Some(&mut running.build.job),
                    None => state.waiting.iter_mut().find(|job| job.key == target),
                };
                match known {
                    Some(job) => {
                        // It now goes first and outlives the automatic setting.
                        if job.reason.is_automatic() {
                            job.order = order;
                        }
                        job.reason = job.reason.joined_by(reason);
                    }
                    None => {
                        state.phases.insert(target.clone(), Phase::waiting_for(work));
                        state.waiting.push(Job {
                            key: target,
                            work,
                            reason,
                            order,
                        });
                    }
                }
            }
        });
    }

    pub fn phase(&self, rom: &Path) -> Option<Phase> {
        self.phase_target(&EffectiveRomSource::BaseRom(rom.to_path_buf()))
    }

    pub fn phase_target(&self, target: &EffectiveRomSource) -> Option<Phase> {
        self.shared.state().phases.get(target).cloned()
    }

    /// Elapsed duration of an actively running build or trial for `rom`.
    pub fn active_elapsed(&self, rom: &Path) -> Option<Duration> {
        self.active_elapsed_target(&EffectiveRomSource::BaseRom(rom.to_path_buf()))
    }

    /// Elapsed duration of an actively running build or trial for `target`.
    pub fn active_elapsed_target(&self, target: &EffectiveRomSource) -> Option<Duration> {
        let now = Instant::now();
        self.shared
            .state()
            .running
            .iter()
            .find(|run| !run.cancelled && &run.build.job.key == target)
            .map(|run| now.saturating_duration_since(run.started_at))
    }

    /// Whether `rom`'s cached native build crashed early on its previous launch,
    /// meaning the next launch will fall back to Dynamic (`NotNative::CrashedEarly`).
    pub fn crashed_early(&self, rom: &Path) -> bool {
        self.shared
            .state()
            .early_crashes
            .contains(&EffectiveRomSource::BaseRom(rom.to_path_buf()))
    }

    /// Look again whether `rom` can still be restarted into its native
    /// version, which another window may have ruled out or replaced since this
    /// one last looked. `Err` says why not. Changes only an offer that is
    /// there: what this window failed at or was told to stop stays as it is.
    #[cfg(test)]
    pub fn recheck(&self, rom: &Path) -> Result<(), String> {
        self.recheck_target(&EffectiveRomSource::BaseRom(rom.to_path_buf()))
    }

    pub fn recheck_target(&self, target: &EffectiveRomSource) -> Result<(), String> {
        self.shared.recheck(target)
    }

    /// [`Self::recheck`] off this thread, for the phase alone.
    #[cfg(test)]
    pub fn recheck_soon(&self, rom: &Path) {
        self.recheck_target_soon(&EffectiveRomSource::BaseRom(rom.to_path_buf()));
    }

    pub fn recheck_target_soon(&self, target: &EffectiveRomSource) {
        if !self.phase_target(target).is_some_and(|phase| phase.is_ready()) {
            return;
        }
        let (shared, owned) = (Arc::clone(&self.shared), target.clone());
        // Reported by `spawn`; the click asks again.
        let _ = spawn("fn64-aot-recheck", move || drop(shared.recheck(&owned)));
    }

    /// Recheck every currently ready shelf build sequentially off the UI thread
    /// (for example when the home window regains focus after a game exited).
    pub fn recheck_ready_soon(&self) {
        let ready: Vec<EffectiveRomSource> = self
            .shared
            .state()
            .phases
            .iter()
            .filter_map(|(target, phase)| phase.is_ready().then(|| target.clone()))
            .collect();
        if ready.is_empty() {
            return;
        }
        let shared = Arc::clone(&self.shared);
        let _ = spawn("fn64-aot-recheck-shelf", move || {
            for target in ready {
                if shared.state().closing {
                    break;
                }
                let _ = shared.recheck(&target);
            }
        });
    }

    /// Remember which engine the player wants for `rom`, which has a native
    /// build. The next build is another question.
    pub fn prefer(&self, rom: &Path, mode: EngineMode) -> Result<(), String> {
        self.prefer_target(&EffectiveRomSource::BaseRom(rom.to_path_buf()), mode)
    }

    pub fn prefer_target(&self, target: &EffectiveRomSource, mode: EngineMode) -> Result<(), String> {
        let decline = mode == EngineMode::InstantPlay;
        let saved = RomImage::read_target(target, &self.shared.outer_paths).and_then(|img| {
            let saved = self.shared.cache.decline(&img.sha256, decline);
            saved.map_err(|error| error.to_string())
        });
        saved.map_err(|error| format!("Cannot save this choice: {error}"))?;
        self.update(|state| {
            if let Some(phase) = state
                .phases
                .get_mut(target)
                .filter(|phase| phase.is_ready())
            {
                *phase = if decline {
                    Phase::Declined
                } else {
                    Phase::Ready
                };
            }
        });
        Ok(())
    }

    /// Whether this manager is building any game. `notify` runs after each
    /// change of the answer. Trials do not count: none runs beside a game.
    pub fn is_building(&self) -> bool {
        let state = self.shared.state();
        state
            .phases
            .values()
            .any(|phase| matches!(phase, Phase::Discovering | Phase::Compiling | Phase::Linking))
            || state
                .running
                .iter()
                .any(|running| !running.cancelled && running.build.job.work == Work::Build)
    }

    /// Whether `rom` already has a working native build and a newer observed
    /// plan awaits a background refresh build or trial.
    #[cfg(test)]
    pub fn needs_observed_refresh(&self, rom: &Path) -> bool {
        self.needs_observed_refresh_target(&EffectiveRomSource::BaseRom(rom.to_path_buf()))
    }

    pub fn needs_observed_refresh_target(&self, target: &EffectiveRomSource) -> bool {
        self.shared
            .state()
            .standings
            .get(target)
            .is_some_and(is_refresh_standing)
    }

    /// Kill running builds and return the player's unfinished base-ROM requests
    /// (ephemeral soft-patched/mod-profiled targets never enter the ROM shelf).
    pub fn shutdown(&self) -> Vec<PathBuf> {
        let mut state = self.shared.state();
        state.closing = true;
        let mut unfinished = state.waiting.clone();
        for running in &mut state.running {
            if !running.cancelled {
                unfinished.push(running.build.job.clone());
            }
            if let Some(leash) = &mut running.leash {
                leash.kill();
            }
        }
        unfinished.retain(|job| !job.reason.is_automatic());
        unfinished.sort_by_key(|job| job.order);
        self.shared.changed.notify_all();
        // Let builds remove their staging folders before the caller execs.
        let _ = self
            .shared
            .changed
            .wait_timeout_while(state, SHUTDOWN_GRACE, |state| !state.running.is_empty());
        unfinished
            .into_iter()
            .filter_map(|job| match job.key {
                EffectiveRomSource::BaseRom(path) => Some(path),
                EffectiveRomSource::SoftPatch { .. } | EffectiveRomSource::ModProfile { .. } => {
                    None
                }
            })
            .collect()
    }
}

impl Drop for AotManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, MetadataExt as _, PermissionsExt as _};
    use std::os::unix::process::CommandExt as _;
    use std::process::Stdio;
    use std::time::Instant;

    const REVISION: &str = "0123abcd";

    pub(crate) struct Bench {
        dir: tempfile::TempDir,
        _forks: std::sync::RwLockReadGuard<'static, ()>,
    }

    impl Bench {
        /// An engine whose builder is `script`; `$ROM` is its input, `$SHA` that
        /// file's digest, `$OUT` the requested output, and `$AS_PROFILE`,
        /// `$AS_OVERLAYS` and `$AS_CLOCK` how to build it. `game NAME` makes that
        /// output: a game that passes its trial, unless `$B/plays` does something
        /// else, where `$NATIVE` is `no` on the dynamic engine.
        pub(crate) fn new(script: &str) -> Self {
            let bench = Self {
                dir: tempfile::tempdir().unwrap(),
                _forks: crate::hold_test_forks(),
            };
            let builder = bench.engine_dir().join(BUILDER);
            std::fs::create_dir_all(bench.engine_dir()).unwrap();
            let text = format!(
                "#!/bin/sh\nwhile [ $# -gt 0 ]; do\n\
                 [ \"$1\" = --out ] && OUT=$2; [ \"$1\" = --rom ] && ROM=$2\n\
                 [ \"$1\" = --profile ] && AS_PROFILE=$2\n\
                 [ \"$1\" = --overlays ] && AS_OVERLAYS=$2\n\
                 [ \"$1\" = --observed-store ] && AS_OBSERVED_STORE=$2; shift; done\n\
                 SHA=$(shasum -a 256 \"$ROM\" | cut -c1-64)\nB={}\nAS_CLOCK={}\n\
                 game() {{ cp $B/game.sh $OUT; echo \"# $1\" >> $OUT; chmod +x $OUT; }}\n\
                 {script}\n",
                bench.dir.path().display(),
                fn64_boot_harness::field_replay::TIMING_REVISION
            );
            std::fs::write(&builder, text).unwrap();
            std::fs::set_permissions(&builder, std::fs::Permissions::from_mode(0o755)).unwrap();
            let game = format!(
                "#!/bin/sh\nB={}\nNATIVE=yes\n\
                 for a; do [ \"$a\" = --no-native ] && NATIVE=no; done\n\
                 echo '[fn64-shell] not a report'\n[ -e $B/plays ] && . $B/plays\n\
                 [ $NATIVE = yes ] && echo '{}' || echo '{}'\n",
                bench.dir.path().display(),
                PICTURE.line(),
                Progress {
                    compiled: 0,
                    ..PICTURE
                }
                .line()
            );
            std::fs::write(bench.dir.path().join("game.sh"), game).unwrap();
            bench
        }

        fn engine_dir(&self) -> PathBuf {
            self.dir.path().join("engine")
        }

        fn cache(&self, revision: &str) -> Cache {
            Cache::new(self.dir.path().join("cache"), revision)
        }

        /// Builds only what is requested.
        fn manager(&self) -> AotManager {
            self.profile().set_automatic(false).unwrap();
            manager_in(self.dir.path(), REVISION, BesideGame::Hold, Play::Nothing)
        }

        fn automatic(&self, revision: &str) -> AotManager {
            manager_in(self.dir.path(), revision, BesideGame::Hold, Play::Nothing)
        }

        /// As the process of a running game hosts it.
        fn beside_a_game(&self, beside_game: BesideGame) -> AotManager {
            manager_in(self.dir.path(), REVISION, beside_game, Play::Solo)
        }

        pub(crate) fn without_a_compiler(&self) -> AotManager {
            AotManager::with_engine(
                self.cache(REVISION),
                Err("it was removed".to_owned()),
                self.profile(),
                BesideGame::Hold,
                Play::Nothing,
                || {},
            )
        }

        pub(crate) fn without_a_game(&self) -> AotManager {
            self.automatic(REVISION)
        }

        /// As [`Self::beside_a_game`], building beside that game.
        pub(crate) fn sharing_with_a_game(
            &self,
            notify: impl Fn() + Send + Sync + 'static,
        ) -> AotManager {
            let cache = self.cache(REVISION);
            let beside = BesideGame::Background;
            manager_with(self.dir.path(), cache, beside, Play::Solo, notify)
        }

        fn profile(&self) -> ProfileState {
            profile_in(self.dir.path())
        }

        /// Another window's game.
        fn lease(&self) -> Lease {
            self.profile().enter(Play::Solo).unwrap()
        }

        pub(crate) fn pids(&self) -> Vec<String> {
            self.lines("started")
        }

        pub(crate) fn lines(&self, file: &str) -> Vec<String> {
            let text = std::fs::read_to_string(self.dir.path().join(file));
            let text = text.unwrap_or_default();
            text.lines().map(str::to_owned).collect()
        }

        pub(crate) fn touch(&self, name: &str) {
            std::fs::write(self.dir.path().join(name), "").unwrap();
        }

        pub(crate) fn rom(&self, name: &str, fill: u8) -> PathBuf {
            let mut image = vec![fill; 0x2000];
            image[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
            let path = self.dir.path().join(name);
            std::fs::write(&path, image).unwrap();
            path
        }

        /// What a trial does, as a shell script.
        fn plays(&self, script: &str) {
            std::fs::write(self.dir.path().join("plays"), script).unwrap();
        }

        /// A finished build of `rom` that nobody has tried.
        fn untried(&self, rom: &Path) -> String {
            let (cache, sha) = (self.cache(REVISION), rom_sha256(rom).unwrap());
            cache.own(&cache.dir(&sha)).unwrap();
            let built = self.dir.path().join("built");
            std::fs::copy(self.dir.path().join("game.sh"), &built).unwrap();
            std::fs::set_permissions(&built, std::fs::Permissions::from_mode(0o755)).unwrap();
            cache.stage(&built, cache.identity_for(&sha), 1.0).unwrap();
            cache.commit(&sha, &built).unwrap();
            sha
        }

        /// How the app starts `rom` now.
        pub(crate) fn start(&self, rom: &Path) -> Start {
            let app = self.dir.path().join("app");
            self.cache(REVISION).start_rom(rom, None, Some(&app))
        }

        /// What a launch in another window records after two crashes.
        pub(crate) fn rule_out(&self, rom: &Path) {
            let sha = rom_sha256(rom).unwrap();
            let recorded = self.cache(REVISION).record_failure(&sha, "ruled out");
            recorded.unwrap();
        }

        pub(crate) fn count(&self, file: &str) -> usize {
            self.lines(file).len()
        }

        /// Whether a build of `rom` was asked to stop, once `manager` has sent
        /// all it had to send.
        pub(crate) fn told_to_stop(&self, manager: &AotManager, rom: &Path) -> bool {
            until("told", || manager.shared.state().stops == 0);
            let dir = self.cache(REVISION).dir(&rom_sha256(rom).unwrap());
            std::fs::read_to_string(dir.join(BUILD_LOCK)).unwrap() == "stop"
        }
    }

    const PICTURE: Progress = Progress {
        fields: aot_trial::FIELDS,
        flat: false,
        compiled: 1,
    };

    impl Cache {
        /// As a build does once it is its turn, and a trial after it.
        fn publish(&self, sha: &str, built: &Path, build_secs: f64) -> std::io::Result<()> {
            self.stage(built, self.identity_for(sha), build_secs)?;
            let lock = self.lock_file(sha, PUBLISH_LOCK)?;
            lock.lock()?;
            self.commit(sha, built)?;
            let build = self.read_receipt(sha).expect("just published");
            let mut record = self.trials(sha, &build.executable_sha256);
            record.passed = Some(Passed {
                fields: aot_trial::FIELDS,
                flat: false,
            });
            self.record_trial(sha, &record)
        }

        fn lookup(&self, sha: &str) -> Option<PathBuf> {
            self.intact(sha).map(|_| self.executable(sha))
        }

        /// The native game such a process becomes, if it does.
        fn launch(
            &self,
            rom: &Path,
            installed: Option<&str>,
            exe: Option<&Path>,
        ) -> Option<Launch> {
            match self.start_rom(rom, installed, exe) {
                Start::Become(launch) => Some(launch),
                Start::AsIs | Start::Dynamic(_) => None,
            }
        }

        fn relaunch_target(
            &self,
            sha: &str,
            installed: Option<&str>,
            exe: Option<&Path>,
        ) -> Option<Launch> {
            match self.start(sha, installed, exe) {
                Start::Become(launch) => Some(launch),
                Start::AsIs | Start::Dynamic(_) => None,
            }
        }
    }

    /// What a builder's `game NAME` was called.
    fn name_of(game: &Path) -> String {
        let text = std::fs::read_to_string(game).unwrap();
        text.lines().last().unwrap().replacen("# ", "", 1)
    }

    fn profile_in(bench: &Path) -> ProfileState {
        let paths = ProfilePaths::resolve(Some(bench));
        ProfileState::new(&paths, Some(bench.join("fn64.toml")))
    }

    fn manager_in(bench: &Path, revision: &str, beside: BesideGame, play: Play) -> AotManager {
        let cache = Cache::new(bench.join("cache"), revision);
        manager_with(bench, cache, beside, play, || {})
    }

    /// The disk is full while `$B/full` exists. With `$B/impatient`, a trial is
    /// silent for too long at once, otherwise never.
    fn manager_with(
        bench: &Path,
        cache: Cache,
        beside: BesideGame,
        play: Play,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> AotManager {
        let engine_dir = bench.join("engine");
        let engine = Engine {
            discover_bin: engine_dir.join(BUILDER),
            shell_jsonl: engine_dir.join(HOST_RECORDS),
            rlib_dir: engine_dir.join("target").join("release").join("deps"),
            dir: engine_dir,
            toolchain_bin: PathBuf::from("/usr/bin"),
            free_space_floor: 1,
            free_space: |game| {
                let bench = game.ancestors().nth(2).expect("cache/<sha> in the bench");
                Ok(u64::from(!bench.join("full").exists()))
            },
            trial_patience: if bench.join("impatient").exists() {
                Duration::ZERO
            } else {
                Duration::from_secs(3600)
            },
            _in_use_lock: None,
        };
        AotManager::with_engine(cache, Ok(engine), profile_in(bench), beside, play, notify)
    }

    fn shelf(games: &[(&PathBuf, Source)]) -> Vec<Shelved> {
        games
            .iter()
            .map(|(path, source)| Shelved {
                path: (*path).clone(),
                source: *source,
            })
            .collect()
    }

    /// One `ps` column of a process, or nothing once it is gone.
    fn ps(column: &str, pid: &str) -> String {
        let column = format!("{column}=");
        let output = Command::new("/bin/ps")
            .args(["-o", &column, "-p", pid])
            .output();
        String::from_utf8(output.unwrap().stdout)
            .unwrap()
            .trim()
            .to_owned()
    }

    pub(crate) fn all_gone(pids: &[String]) -> bool {
        assert!(!pids.is_empty());
        pids.iter().all(|pid| {
            let stat = ps("stat", pid);
            stat.is_empty() || stat.starts_with('Z')
        })
    }

    /// How many times this process has `file` open.
    fn times_open(file: &Path) -> usize {
        let Ok(file) = std::fs::metadata(file) else {
            return 0;
        };
        // SAFETY: an all-zero stat is valid, and fstat(2) only writes to it.
        let open = |fd| unsafe {
            let mut stat: libc::stat = std::mem::zeroed();
            libc::fstat(fd, &mut stat) == 0
                && (stat.st_dev as u64, stat.st_ino as u64) == (file.dev(), file.ino())
        };
        (0..1024).filter(|fd| open(*fd)).count()
    }

    /// Has no deadline, which a busy disk could miss. What never happens is
    /// ended by the test runner (`.config/nextest.toml`), after this said what
    /// it was waiting for.
    pub(crate) fn until(what: &str, mut done: impl FnMut() -> bool) {
        let start = Instant::now();
        let mut said = false;
        while !done() {
            if !said && start.elapsed() > Duration::from_secs(20) {
                eprintln!("still waiting: {what}");
                said = true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A builder with a child of its own that runs until `$B/go` exists.
    pub(crate) const WAIT: &str = "echo $$ >> $B/started\nsleep 600 &\necho $! >> $B/started\n\
                        while [ ! -e $B/go ]; do sleep 0.01; done\nkill $!\n";
    /// Reports what this engine should, except what the script has set.
    pub(crate) const BUILT: &str = r#"echo "{\"schema\":\"fn64.aot-probe.build.v1\",\"status\":\"built\",\"rom_sha256\":\"$SHA\",\"build_secs\":1.5,\"fn64_sha\":\"${REV-$(basename $TMPDIR)}\",\"dirty\":\"${DIRTY-false}\",\"profile\":\"${PROFILE-$AS_PROFILE}\",\"overlay_policy\":\"${OVERLAYS-$AS_OVERLAYS}\",\"timing_revision\":\"${CLOCK-$AS_CLOCK}\",\"overlays\":{\"compiled\":3}}""#;

    #[test]
    fn zip_native_build_stages_canonical_bytes_and_raw_copy_reuses_receipt() {
        let bench = Bench::new(&format!("echo x >> $B/runs\ngame native\n{BUILT}"));
        let raw = bench.rom("source.z64", 9);
        let sha = rom_sha256(&raw).unwrap();
        let mut bytes = std::fs::read(&raw).unwrap();
        bytes.chunks_exact_mut(2).for_each(<[u8]>::reverse);
        let archive = raw.with_extension("zip");
        let original = crate::zip_fixture::build_zip(&[("copy.v64", &bytes, 8)]);
        std::fs::write(&archive, &original).unwrap();
        let manager = bench.manager();
        manager.request([archive.clone()]);
        until("archive ready", || {
            manager.phase(&archive) == Some(Phase::Ready)
        });
        assert!(bench.cache(REVISION).lookup(&sha).is_some());
        let next = bench.manager();
        next.shelve(shelf(&[(&raw, Source::Found)]));
        until("raw ready", || next.phase(&raw) == Some(Phase::Ready));
        assert_eq!(bench.count("runs"), 1);
        assert_eq!(std::fs::read(&archive).unwrap(), original);
    }

    #[test]
    fn a_build_publishes_one_native_game_that_later_managers_find() {
        let bench = Bench::new(&format!(
            "echo x >> $B/runs\n\
             echo '{{\"schema\":\"fn64.aot-probe.stage.v1\",\"stage\":\"compiling\"}}'\n\
             while [ ! -e $B/go ]; do sleep 0.01; done\n\
             game native\n{BUILT}"
        ));
        let rom = bench.rom("a.z64", 1);
        let twin = bench.rom("copy of a.z64", 1);
        let sha = rom_sha256(&rom).unwrap();
        let manager = bench.manager();
        manager.request([rom.clone(), twin.clone(), rom.clone()]);
        until("compiling", || {
            [&rom, &twin]
                .iter()
                .any(|path| manager.phase(path) == Some(Phase::Compiling))
        });
        assert_eq!(bench.cache(REVISION).lookup(&sha), None);
        std::fs::write(bench.dir.path().join("go"), "").unwrap();
        until("both copies ready", || {
            [&rom, &twin]
                .iter()
                .all(|path| manager.phase(path) == Some(Phase::Ready))
        });
        assert_eq!(bench.count("runs"), 1, "identical ROMs build once");

        let cache = bench.cache(REVISION);
        let game = cache.lookup(&sha).expect("published");
        assert_eq!(game, cache.dir(&sha).join(format!("fn64-{sha}")));
        assert_eq!(bench.cache("other").lookup(&sha), None, "stale engine");
        let leftovers = std::fs::read_dir(cache.dir(&sha))
            .unwrap()
            .filter(|item| {
                let name = item.as_ref().unwrap().file_name();
                let name = name.to_string_lossy();
                name.starts_with(STAGING_PREFIX) || name.starts_with(LEGACY_STAGING_PREFIX)
            })
            .count();
        assert_eq!(leftovers, 0);

        let next = bench.manager();
        next.shelve(shelf(&[(&rom, Source::Found)]));
        until("scan", || next.phase(&rom) == Some(Phase::Ready));
        std::fs::write(&game, "truncated").unwrap();
        assert_eq!(cache.lookup(&sha), None, "a damaged game is a miss");
    }

    #[test]
    fn a_rom_replaced_during_its_build_does_not_change_what_is_published() {
        let bench = Bench::new(&format!(
            "touch $B/started\nwhile [ ! -e $B/go ]; do sleep 0.01; done\n\
             SHA=$(shasum -a 256 \"$ROM\" | cut -c1-64)\ngame $SHA\n{BUILT}"
        ));
        let rom = bench.rom("a.z64", 1);
        let original = rom_sha256(&rom).unwrap();
        let manager = bench.manager();
        manager.request([rom.clone()]);
        until("builder start", || {
            bench.dir.path().join("started").exists()
        });
        bench.rom("a.z64", 2);
        let replacement = rom_sha256(&rom).unwrap();
        std::fs::write(bench.dir.path().join("go"), "").unwrap();
        until("ready", || manager.phase(&rom) == Some(Phase::Ready));

        let cache = bench.cache(REVISION);
        // The trial finds another game in the file, which is then built too.
        for sha in [original, replacement] {
            let game = cache.lookup(&sha).expect("published");
            assert_eq!(name_of(&game), sha);
        }
    }

    #[test]
    fn a_build_reported_as_anything_else_is_not_published() {
        let bench = Bench::new(&format!("game native\n. $B/claims\n{BUILT}"));
        let rom = bench.rom("a.z64", 1);
        let sha = rom_sha256(&rom).unwrap();
        let manager = bench.manager();
        for claim in [
            "SHA=beef",
            "REV=other",
            "REV=",
            "DIRTY=true",
            "PROFILE=play-o2",
            "OVERLAYS=dynamic",
            "OVERLAYS=",
            "CLOCK=other",
            "CLOCK=",
        ] {
            std::fs::write(bench.dir.path().join("claims"), claim).unwrap();
            manager.request([rom.clone()]);
            until(claim, || {
                matches!(manager.phase(&rom), Some(Phase::Failed(_)))
            });
            assert_eq!(bench.cache(REVISION).lookup(&sha), None, "{claim}");
        }
        std::fs::write(bench.dir.path().join("claims"), "").unwrap();
        manager.request([rom.clone()]);
        until("honest", || manager.phase(&rom) == Some(Phase::Ready));

        // As written before receipts said how a game was built.
        let cache = bench.cache(REVISION);
        let text = std::fs::read(cache.receipt(&sha)).unwrap();
        let mut receipt: serde_json::Value = serde_json::from_slice(&text).unwrap();
        assert_eq!(receipt["profile"], "play-native");
        assert_eq!(receipt["overlays"], "native");
        receipt["timing_revision"] = "issue".into();
        std::fs::write(cache.receipt(&sha), receipt.to_string()).unwrap();
        assert_eq!(cache.standing(&sha), Standing::Stale);
        receipt.as_object_mut().unwrap().remove("timing_revision");
        std::fs::write(cache.receipt(&sha), receipt.to_string()).unwrap();
        let of_play = legacy_timing() == fn64_boot_harness::field_replay::TIMING_REVISION;
        assert_eq!(cache.lookup(&sha).is_some(), of_play);
        receipt.as_object_mut().unwrap().remove("overlays");
        std::fs::write(cache.receipt(&sha), receipt.to_string()).unwrap();
        assert_eq!(cache.standing(&sha), Standing::Stale);
    }

    #[test]
    fn a_build_with_another_overlay_policy_is_never_picked() {
        for policies in [["dynamic", "native"], ["native", "dynamic"]] {
            let bench = Bench::new(&format!("game $AS_OVERLAYS\n{BUILT}"));
            let rom = bench.rom("a.z64", 1);
            let sha = rom_sha256(&rom).unwrap();
            let app = bench.dir.path().join("fn64");
            let [made, wanted] = policies.map(|overlays| Cache {
                overlays,
                ..bench.cache(REVISION)
            });
            let build = |cache: &Cache| {
                let (cache, play) = (cache.clone(), Play::Nothing);
                let manager = manager_with(bench.dir.path(), cache, BesideGame::Hold, play, || {});
                manager.shelve(shelf(&[(&rom, Source::Played)]));
                until("ready", || manager.phase(&rom) == Some(Phase::Ready));
            };
            // What a launch would start.
            let picked = |cache: &Cache| {
                let launch = cache.relaunch_target(&sha, None, Some(&app))?;
                launch.give_up();
                Some(name_of(&launch.game))
            };
            let text = |cache: &Cache| Some(cache.overlays.to_owned());

            build(&made);
            assert_eq!(picked(&made), text(&made));
            assert_eq!(wanted.standing(&sha), Standing::Stale, "{policies:?}");
            assert_eq!((picked(&wanted), wanted.lookup(&sha)), (None, None));
            // Built again unasked, and then the first one is gone for good.
            build(&wanted);
            assert_eq!(picked(&wanted), text(&wanted));
            assert_eq!(made.standing(&sha), Standing::Stale, "{policies:?}");
            assert_eq!((picked(&made), made.lookup(&sha)), (None, None));
            // Nor does a failure of one rule out the other.
            made.record_failure(&sha, "compiler error").unwrap();
            assert!(matches!(made.standing(&sha), Standing::Failed(_)));
            assert_eq!(wanted.standing(&sha), Standing::Current);
        }
    }

    #[test]
    fn cache_identity_misses_when_capture_policy_or_observed_plan_changes() {
        let bench = Bench::new(&format!("game plain\n{BUILT}"));
        let rom = bench.rom("a.z64", 1);
        let sha = rom_sha256(&rom).unwrap();
        let plain = bench.cache(REVISION);
        let manager = manager_with(
            bench.dir.path(),
            plain.clone(),
            BesideGame::Hold,
            Play::Nothing,
            || {},
        );
        manager.shelve(shelf(&[(&rom, Source::Played)]));
        until("ready", || manager.phase(&rom) == Some(Phase::Ready));

        // Existing receipts without capture/observed fields stay valid for default policy.
        let mut receipt: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(plain.receipt(&sha)).unwrap()).unwrap();
        receipt.as_object_mut().unwrap().remove("capture_policy");
        receipt
            .as_object_mut()
            .unwrap()
            .remove("observed_plan_digest");
        std::fs::write(plain.receipt(&sha), receipt.to_string()).unwrap();
        assert_eq!(plain.standing(&sha), Standing::Current);
        assert!(plain.lookup(&sha).is_some());

        // Changing capture_policy (word limit, image limit, or receipt digest)
        // or observed_plan_digest produces a clean cache miss.
        let digest_a = "1".repeat(64);
        let digest_b = "2".repeat(64);
        for policy in [
            CapturePolicy::LadderV1 {
                word_limit: 32 * 1024,
                image_limit: 64,
            },
            CapturePolicy::Receipt {
                word_limit: 32 * 1024,
                image_limit: 64,
                receipt_sha256: digest_a.clone(),
            },
            CapturePolicy::Unrecognized("future-format:1".to_owned()),
        ] {
            let candidate = Cache {
                capture_policy: policy,
                ..plain.clone()
            };
            assert_eq!(candidate.standing(&sha), Standing::Stale);
            assert!(candidate.lookup(&sha).is_none());
        }

        // Builder stamps distinguish word_limit, image_limit, receipt_sha256,
        // and never conflate an unrecognized stamp with a 0-word Receipt policy.
        let p_base = CapturePolicy::parse_builder_stamp(&format!("receipt:32768:64:{digest_a}"));
        let p_words = CapturePolicy::parse_builder_stamp(&format!("receipt:8192:64:{digest_a}"));
        let p_images = CapturePolicy::parse_builder_stamp(&format!("receipt:32768:1:{digest_a}"));
        let p_receipt = CapturePolicy::parse_builder_stamp(&format!("receipt:32768:64:{digest_b}"));
        let p_zero = CapturePolicy::parse_builder_stamp(&format!("receipt:0:64:{digest_a}"));
        let p_unknown = CapturePolicy::parse_builder_stamp("receipt:32768");
        assert_eq!(
            p_base,
            CapturePolicy::Receipt {
                word_limit: 32768,
                image_limit: 64,
                receipt_sha256: digest_a,
            }
        );
        assert_ne!(p_base, p_words);
        assert_ne!(p_base, p_images);
        assert_ne!(p_base, p_receipt);
        assert_eq!(p_unknown, CapturePolicy::Unrecognized("receipt:32768".to_owned()));
        assert_ne!(p_unknown, p_zero);
        assert_ne!(p_unknown, CapturePolicy::None);

        let with_observed = Cache {
            observed_plan_digest: ObservedPlanDigest(Some("a".repeat(64))),
            ..plain.clone()
        };
        // N2: a newer observed plan triggers a non-blocking background refresh
        // without retiring the working native build into Stale.
        assert_eq!(with_observed.standing(&sha), Standing::RefreshObserved);
        assert!(with_observed.lookup(&sha).is_none());
        let app = bench.dir.path().join("fn64");
        let launch = with_observed
            .relaunch_target(&sha, None, Some(&app))
            .expect("working native build must stay launchable during RefreshObserved");
        assert_eq!(name_of(&launch.game), "plain");
        launch.give_up();
    }

    #[test]
    fn persisted_observed_plan_busts_cache_passes_store_and_matches_runtime_digest() {
        let write_plan = |observed_dir: &Path, rom_sha: &str, va: u32, page_sha: &str| -> String {
            std::fs::create_dir_all(observed_dir).unwrap();
            let persisted = PersistedObservedPlan {
                schema: OBSERVED_PLAN_SCHEMA.to_owned(),
                rom_sha256: rom_sha.to_owned(),
                word_limit: 256 * 1024,
                image_limit: 256,
                plan_sha256: String::new(),
                pages: vec![PersistedObservedPlanPage {
                    va_start: va,
                    pa_start: va & 0x1fff_ffff,
                    byte_len: 4096,
                    page_sha256: page_sha.to_owned(),
                    multi_version: false,
                }],
            };
            let digest = compute_observed_plan_sha256(&persisted);
            #[cfg(feature = "runtime-rom")]
            {
                let mut rt_plan = fn64_cpu_runtime::ObservedPlanV1 {
                    schema: OBSERVED_PLAN_SCHEMA.to_owned(),
                    rom_sha256: rom_sha.to_owned(),
                    word_limit: 256 * 1024,
                    image_limit: 256,
                    total_dynamic_instructions: 100_000,
                    plan_sha256: String::new(),
                    pages: vec![fn64_cpu_runtime::ObservedPlanPageV1 {
                        va_start: va,
                        pa_start: va & 0x1fff_ffff,
                        byte_len: 4096,
                        page_sha256: page_sha.to_owned(),
                        executed_instructions: 100_000,
                        executions: 25_000,
                        admissions: 1,
                        executed_words: 32,
                        multi_version: false,
                    }],
                };
                rt_plan.plan_sha256 = rt_plan.compute_plan_sha256();
                assert_eq!(
                    digest, rt_plan.plan_sha256,
                    "shell and runtime observed plan digests must match byte-for-byte"
                );
            }
            let payload = serde_json::json!({
                "schema": OBSERVED_PLAN_SCHEMA,
                "rom_sha256": rom_sha,
                "word_limit": 256 * 1024,
                "image_limit": 256,
                "total_dynamic_instructions": 100_000,
                "plan_sha256": digest,
                "pages": [{
                    "va_start": va,
                    "pa_start": va & 0x1fff_ffff,
                    "byte_len": 4096,
                    "page_sha256": page_sha,
                    "executed_instructions": 100_000,
                    "executions": 25_000,
                    "admissions": 1,
                    "executed_words": 32,
                    "multi_version": false,
                }],
            });
            std::fs::write(
                observed_dir.join("plan.json"),
                serde_json::to_vec_pretty(&payload).unwrap(),
            )
            .unwrap();
            digest
        };

        // Builder echoes observed_plan_digest from $AS_OBSERVED_STORE/plan.json when passed.
        let bench = Bench::new(
            r#"echo "${AS_OBSERVED_STORE:-none}" >> "$B/stores"
OBS_FIELD=""
TAG="plain"
if [ -n "$AS_OBSERVED_STORE" ]; then
  DIGEST=$(sed -n 's/.*"plan_sha256"[[:space:]]*:[[:space:]]*"\([0-9a-f]\{64\}\)".*/\1/p' "$AS_OBSERVED_STORE/plan.json" | head -n 1)
  OBS_FIELD=",\"observed_plan_digest\":\"$DIGEST\""
  TAG="obs-$DIGEST"
fi
game "$TAG"
echo "{\"schema\":\"fn64.aot-probe.build.v1\",\"status\":\"built\",\"rom_sha256\":\"$SHA\",\"timing_revision\":\"$AS_CLOCK\",\"fn64_sha\":\"0123abcd\",\"dirty\":\"false\",\"profile\":\"$AS_PROFILE\",\"overlay_policy\":\"$AS_OVERLAYS\",\"build_secs\":1.0${OBS_FIELD}}"
"#,
        );
        let rom = bench.rom("a.z64", 1);
        let sha = rom_sha256(&rom).unwrap();
        let cache = bench.cache(REVISION);
        let app = bench.dir.path().join("fn64");

        // Build 1: no observed/plan.json -> plain native build succeeds.
        let manager = manager_with(
            bench.dir.path(),
            cache.clone(),
            BesideGame::Hold,
            Play::Nothing,
            || {},
        );
        manager.shelve(shelf(&[(&rom, Source::Played)]));
        until("ready plain", || manager.phase(&rom) == Some(Phase::Ready));
        assert_eq!(cache.standing(&sha), Standing::Current);
        assert!(cache.read_receipt(&sha).unwrap().identity.observed_plan_digest.is_none());

        // Write observed/plan.json (Plan 1) -> RefreshObserved while plain build stays active!
        let obs_dir = cache.observed_dir(&sha);
        let digest_1 = write_plan(&obs_dir, &sha, 0x8020_0000, &"1".repeat(64));
        assert_eq!(cache.standing(&sha), Standing::RefreshObserved);
        {
            let launch_before = cache
                .relaunch_target(&sha, None, Some(&app))
                .expect("plain build stays launchable before refresh completes");
            assert_eq!(name_of(&launch_before.game), "plain");
            launch_before.give_up();
        }

        // Build 2: manager refreshes in background passing --observed-store and promotes digest_1.
        drop(manager);
        let manager2 = manager_with(
            bench.dir.path(),
            cache.clone(),
            BesideGame::Hold,
            Play::Nothing,
            || {},
        );
        manager2.shelve(shelf(&[(&rom, Source::Played)]));
        until("promoted obs1", || {
            cache.standing(&sha) == Standing::Current && !manager2.needs_observed_refresh(&rom)
        });
        assert_eq!(manager2.phase(&rom), Some(Phase::Ready));
        assert_eq!(
            cache.read_receipt(&sha).unwrap().identity.observed_plan_digest,
            ObservedPlanDigest(Some(digest_1.clone()))
        );
        {
            let launch_after = cache
                .relaunch_target(&sha, None, Some(&app))
                .expect("promoted obs1 build is launchable");
            assert_eq!(name_of(&launch_after.game), format!("obs-{digest_1}"));
            launch_after.give_up();
        }

        // Update observed/plan.json (Plan 2 with different page digest) -> RefreshObserved again,
        // keeping obs1 active until Plan 2 succeeds!
        let digest_2 = write_plan(&obs_dir, &sha, 0x8020_0000, &"2".repeat(64));
        assert_ne!(digest_1, digest_2);
        assert_eq!(cache.standing(&sha), Standing::RefreshObserved);
        {
            let launch_obs1 = cache
                .relaunch_target(&sha, None, Some(&app))
                .expect("obs1 build stays launchable while Plan 2 awaits refresh");
            assert_eq!(name_of(&launch_obs1.game), format!("obs-{digest_1}"));
            launch_obs1.give_up();
        }

        // Tampered plan_sha256 is rejected safely (falls back to None, does not degrade active build).
        std::fs::write(
            obs_dir.join("plan.json"),
            format!(
                r#"{{"schema":"{OBSERVED_PLAN_SCHEMA}","rom_sha256":"{sha}","word_limit":262144,"image_limit":256,"plan_sha256":"{}","pages":[{{"va_start":2149580800,"pa_start":2097152,"byte_len":4096,"page_sha256":"{}","multi_version":false}}]}}"#,
                "f".repeat(64),
                "2".repeat(64)
            ),
        )
        .unwrap();
        assert_eq!(
            cache.observed_plan_digest_for(&sha),
            ObservedPlanDigest::none()
        );
        assert_eq!(cache.standing(&sha), Standing::Current);

        let stores = std::fs::read_to_string(bench.dir.path().join("stores")).unwrap();
        let lines: Vec<&str> = stores.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], "none");
        assert_eq!(PathBuf::from(lines[1]), obs_dir);
    }

    fn write_test_observed_plan(
        observed_dir: &Path,
        rom_sha: &str,
        va: u32,
        page_sha: &str,
    ) -> String {
        std::fs::create_dir_all(observed_dir).unwrap();
        let persisted = PersistedObservedPlan {
            schema: OBSERVED_PLAN_SCHEMA.to_owned(),
            rom_sha256: rom_sha.to_owned(),
            word_limit: 256 * 1024,
            image_limit: 256,
            plan_sha256: String::new(),
            pages: vec![PersistedObservedPlanPage {
                va_start: va,
                pa_start: va & 0x1fff_ffff,
                byte_len: 4096,
                page_sha256: page_sha.to_owned(),
                multi_version: false,
            }],
        };
        let digest = compute_observed_plan_sha256(&persisted);
        let payload = serde_json::json!({
            "schema": OBSERVED_PLAN_SCHEMA,
            "rom_sha256": rom_sha,
            "word_limit": 256 * 1024,
            "image_limit": 256,
            "total_dynamic_instructions": 100_000,
            "plan_sha256": digest,
            "pages": [{
                "va_start": va,
                "pa_start": va & 0x1fff_ffff,
                "byte_len": 4096,
                "page_sha256": page_sha,
                "executed_instructions": 100_000,
                "executions": 25_000,
                "admissions": 1,
                "executed_words": 32,
                "multi_version": false,
            }],
        });
        std::fs::write(
            observed_dir.join("plan.json"),
            serde_json::to_vec_pretty(&payload).unwrap(),
        )
        .unwrap();
        digest
    }

    /// Opus R1 N1 regression test (forced interleaving via `$B/go` barrier):
    /// If `observed/plan.json` changes to Plan 2 while a Plan 1 build is in
    /// flight and Plan 1 fails, the failure record MUST bind to Plan 1's exact
    /// `observed_plan_digest` so Plan 2 is NOT poisoned and builds cleanly.
    #[test]
    fn failed_build_binds_failure_record_to_built_observed_plan_digest() {
        let bench = Bench::new(
            r#"DIGEST=$(sed -n 's/.*"plan_sha256"[[:space:]]*:[[:space:]]*"\([0-9a-f]\{64\}\)".*/\1/p' "$AS_OBSERVED_STORE/plan.json" | head -n 1)
echo "$DIGEST" >> "$B/built_digests"
if [ "$DIGEST" = "$(cat "$B/plan1_digest")" ]; then
  touch "$B/plan1_started"
  while [ ! -e "$B/go_plan1" ]; do sleep 0.01; done
  exit 3
fi
game "plan2-$DIGEST"
echo "{\"schema\":\"fn64.aot-probe.build.v1\",\"status\":\"built\",\"rom_sha256\":\"$SHA\",\"timing_revision\":\"$AS_CLOCK\",\"fn64_sha\":\"0123abcd\",\"dirty\":\"false\",\"profile\":\"$AS_PROFILE\",\"overlay_policy\":\"$AS_OVERLAYS\",\"build_secs\":1.0,\"observed_plan_digest\":\"$DIGEST\"}"
"#,
        );
        let rom = bench.rom("a.z64", 1);
        let sha = rom_sha256(&rom).unwrap();
        let cache = bench.cache(REVISION);
        let obs_dir = cache.observed_dir(&sha);

        let plan1 = write_test_observed_plan(&obs_dir, &sha, 0x8020_0000, &"1".repeat(64));
        std::fs::write(bench.dir.path().join("plan1_digest"), &plan1).unwrap();

        let manager = manager_with(
            bench.dir.path(),
            cache.clone(),
            BesideGame::Hold,
            Play::Nothing,
            || {},
        );
        manager.shelve(shelf(&[(&rom, Source::Played)]));
        until("plan1 build in flight", || {
            bench.dir.path().join("plan1_started").exists()
        });

        // Interleaving: write Plan 2 while Plan 1's build is still in flight.
        let plan2 = write_test_observed_plan(&obs_dir, &sha, 0x8020_0000, &"2".repeat(64));
        assert_ne!(plan1, plan2);

        // Release Plan 1 so it fails. Its failure must bind to Plan 1, NOT Plan 2,
        // allowing the manager to immediately build and publish Plan 2.
        bench.touch("go_plan1");
        until("plan2 built and ready", || {
            manager.phase(&rom) == Some(Phase::Ready)
                && cache.standing(&sha) == Standing::Current
                && cache.read_receipt(&sha).is_some_and(|r| {
                    r.identity.observed_plan_digest == ObservedPlanDigest(Some(plan2.clone()))
                })
        });
        assert_eq!(manager.phase(&rom), Some(Phase::Ready));
        let digests = bench.lines("built_digests");
        assert_eq!(digests, vec![plan1.clone(), plan2.clone()]);

        // Also verify directly at the cache layer: a failure recorded while
        // building Plan 1 never masks Plan 2.
        let mut plan1_id = cache.identity_for(&sha);
        plan1_id.observed_plan_digest = ObservedPlanDigest(Some(plan1));
        cache
            .record_failure_for(&sha, plan1_id.clone(), "plan1 compiler error")
            .unwrap();
        let stored = cache.read_failure(&sha).expect("failure stored");
        assert_eq!(stored.identity, plan1_id);
        assert_eq!(
            cache.standing(&sha),
            Standing::Current,
            "Plan 1 failure record must not poison Plan 2"
        );
    }

    /// Opus R1 N2 regression test (forced interleaving via `$B/go` barrier):
    /// Writing a newer `observed/plan.json` MUST NOT retire a working native
    /// build into `Stale` or force dynamic fallback — the active build remains
    /// launchable (`Phase::Ready`) while `RefreshObserved` compiles and trials
    /// in the background, keeps active on both compile failure and trial
    /// refusal, and atomically swaps in only once the upgraded build passes its
    /// trial.
    #[test]
    fn newer_observed_plan_keeps_working_native_build_active_through_refresh_and_failure() {
        let bench = Bench::new(
            r#"OBS_FIELD=""
TAG="v1"
if [ -n "$AS_OBSERVED_STORE" ]; then
  DIGEST=$(sed -n 's/.*"plan_sha256"[[:space:]]*:[[:space:]]*"\([0-9a-f]\{64\}\)".*/\1/p' "$AS_OBSERVED_STORE/plan.json" | head -n 1)
  OBS_FIELD=",\"observed_plan_digest\":\"$DIGEST\""
  echo "$DIGEST" >> "$B/refresh_attempts"
  if [ "$DIGEST" = "$(cat "$B/plan1_digest" 2>/dev/null)" ]; then
    touch "$B/plan1_building"
    while [ ! -e "$B/go_plan1" ]; do sleep 0.01; done
    exit 3
  fi
  if [ "$DIGEST" = "$(cat "$B/plan2_digest" 2>/dev/null)" ]; then
    TAG="v2-bad-trial"
  else
    touch "$B/plan3_building"
    while [ ! -e "$B/go_plan3" ]; do sleep 0.01; done
    TAG="v3-good"
  fi
fi
game "$TAG"
echo "{\"schema\":\"fn64.aot-probe.build.v1\",\"status\":\"built\",\"rom_sha256\":\"$SHA\",\"timing_revision\":\"$AS_CLOCK\",\"fn64_sha\":\"0123abcd\",\"dirty\":\"false\",\"profile\":\"$AS_PROFILE\",\"overlay_policy\":\"$AS_OVERLAYS\",\"build_secs\":1.0${OBS_FIELD}}"
"#,
        );
        // Make `v2-bad-trial` fail its native trial (exit 1) while `v1` and `v3-good` pass.
        bench.plays(
            r#"if [ "$NATIVE" = yes ] && grep -q '# v2-bad-trial' "$0"; then exit 1; fi"#,
        );

        let rom = bench.rom("a.z64", 1);
        let sha = rom_sha256(&rom).unwrap();
        let cache = bench.cache(REVISION);
        let app = bench.dir.path().join("fn64");
        let obs_dir = cache.observed_dir(&sha);

        let active_name = || -> String {
            let launch = cache
                .relaunch_target(&sha, None, Some(&app))
                .expect("working native build must stay launchable throughout N2");
            let name = name_of(&launch.game);
            launch.give_up();
            name
        };

        // 1. Build working baseline native build (v1).
        let manager = manager_with(
            bench.dir.path(),
            cache.clone(),
            BesideGame::Hold,
            Play::Nothing,
            || {},
        );
        manager.shelve(shelf(&[(&rom, Source::Played)]));
        until("v1 ready", || cache.standing(&sha) == Standing::Current);
        assert_eq!(active_name(), "v1");
        drop(manager);

        // 2. Write Plan 1 -> Standing::RefreshObserved (NOT Stale), v1 stays active.
        let plan1 = write_test_observed_plan(&obs_dir, &sha, 0x8020_0000, &"1".repeat(64));
        std::fs::write(bench.dir.path().join("plan1_digest"), &plan1).unwrap();
        assert_eq!(cache.standing(&sha), Standing::RefreshObserved);
        assert_eq!(active_name(), "v1");

        // Start background refresh for Plan 1; verify v1 stays active while compiling
        // AND stays active after Plan 1's compile fails (no Failed phase, no loop).
        let manager1 = manager_with(
            bench.dir.path(),
            cache.clone(),
            BesideGame::Hold,
            Play::Nothing,
            || {},
        );
        manager1.shelve(shelf(&[(&rom, Source::Played)]));
        until("plan1 compiling", || {
            bench.dir.path().join("plan1_building").exists()
        });
        assert_eq!(manager1.phase(&rom), Some(Phase::Ready));
        assert!(manager1.is_building());
        assert_eq!(active_name(), "v1");

        bench.touch("go_plan1");
        until("plan1 failure settled", || {
            cache.standing(&sha) == Standing::Current && !manager1.is_building()
        });
        assert_eq!(manager1.phase(&rom), Some(Phase::Ready));
        assert_eq!(active_name(), "v1");
        assert_eq!(
            cache.read_failure(&sha).unwrap().identity.observed_plan_digest,
            ObservedPlanDigest(Some(plan1.clone()))
        );
        drop(manager1);

        // 3. Write Plan 2 (compiles into refresh/ but FAILS its trial!) -> v1 STILL stays active!
        let plan2 = write_test_observed_plan(&obs_dir, &sha, 0x8020_0000, &"2".repeat(64));
        std::fs::write(bench.dir.path().join("plan2_digest"), &plan2).unwrap();
        assert_eq!(cache.standing(&sha), Standing::RefreshObserved);
        let manager2 = manager_with(
            bench.dir.path(),
            cache.clone(),
            BesideGame::Hold,
            Play::Nothing,
            || {},
        );
        manager2.shelve(shelf(&[(&rom, Source::Played)]));
        until("plan2 trial refusal settled", || {
            cache.standing(&sha) == Standing::Current
                && !manager2.needs_observed_refresh(&rom)
                && cache.read_failure(&sha).is_some_and(|f| {
                    f.identity.observed_plan_digest == ObservedPlanDigest(Some(plan2.clone()))
                })
        });
        assert_eq!(manager2.phase(&rom), Some(Phase::Ready));
        assert_eq!(active_name(), "v1");
        assert!(!cache.refresh_dir(&sha).exists(), "failed refresh candidate must be cleaned");
        drop(manager2);

        // 4. Write Plan 3 while another solo game is playing (BesideGame::Background):
        //    compile runs in background -> RefreshUntried (v1 STILL active!) ->
        //    once solo game ends, trial passes -> atomic swap to v3-good!
        let plan3 = write_test_observed_plan(&obs_dir, &sha, 0x8020_0000, &"3".repeat(64));
        let lease = bench.lease();
        let manager3 = manager_with(
            bench.dir.path(),
            cache.clone(),
            BesideGame::Background,
            Play::Nothing,
            || {},
        );
        manager3.shelve(shelf(&[(&rom, Source::Played)]));
        until("plan3 compiling beside game", || {
            bench.dir.path().join("plan3_building").exists()
        });
        assert_eq!(active_name(), "v1");
        bench.touch("go_plan3");
        until("plan3 compiled and waiting for trial", || {
            cache.standing(&sha) == Standing::RefreshUntried
                && manager3.needs_observed_refresh(&rom)
                && !manager3.is_building()
        });
        assert_eq!(manager3.phase(&rom), Some(Phase::Ready));
        assert!(manager3.needs_observed_refresh(&rom));
        assert_eq!(
            active_name(),
            "v1",
            "active native build must stay v1 while upgraded candidate awaits trial"
        );

        // End the other game -> trial runs on refresh/ candidate and promotes v3-good.
        drop(lease);
        until("plan3 promoted", || {
            cache.standing(&sha) == Standing::Current && !manager3.needs_observed_refresh(&rom)
        });
        assert_eq!(manager3.phase(&rom), Some(Phase::Ready));
        assert!(!manager3.needs_observed_refresh(&rom));
        assert_eq!(active_name(), "v3-good");
        assert_eq!(
            cache.read_receipt(&sha).unwrap().identity.observed_plan_digest,
            ObservedPlanDigest(Some(plan3))
        );
        assert!(!cache.refresh_dir(&sha).exists());
        drop(manager3);

        // 5. Post-session `finish()` (the `--finish-native-build` path) picks up a
        //    newly flushed Plan 4, builds + trials in background, and promotes it
        //    while keeping v3-good active until promotion.
        let plan4 = write_test_observed_plan(&obs_dir, &sha, 0x8020_0000, &"4".repeat(64));
        assert_eq!(cache.standing(&sha), Standing::RefreshObserved);
        assert_eq!(active_name(), "v3-good");
        let finisher = manager_with(
            bench.dir.path(),
            cache.clone(),
            BesideGame::Hold,
            Play::Nothing,
            || {},
        );
        finisher.finish(rom.clone());
        assert_eq!(cache.standing(&sha), Standing::Current);
        assert_eq!(
            cache.read_receipt(&sha).unwrap().identity.observed_plan_digest,
            ObservedPlanDigest(Some(plan4))
        );
        assert_eq!(active_name(), "v3-good");
    }

    /// Apps before #1041 built with `--overlays dynamic`.
    #[test]
    fn a_game_built_without_overlays_plays_dynamically_until_it_is_built_again() {
        let bench = Bench::new(&format!(
            "echo $AS_OVERLAYS >> $B/runs\n\
             if [ $AS_OVERLAYS = native ]; then\n{WAIT}[ -e $B/fail ] && exit 3\nfi\n\
             game $AS_OVERLAYS\n{BUILT}"
        ));
        let rom = bench.rom("a.z64", 1);
        let sha = rom_sha256(&rom).unwrap();
        let app = bench.dir.path().join("fn64");
        let games = shelf(&[(&rom, Source::Played)]);
        let earlier = Cache {
            overlays: "dynamic",
            ..bench.cache(REVISION)
        };
        let manager = {
            let (cache, play) = (earlier.clone(), Play::Nothing);
            manager_with(bench.dir.path(), cache, BesideGame::Hold, play, || {})
        };
        manager.shelve(games.clone());
        until("the earlier build", || {
            manager.phase(&rom) == Some(Phase::Ready)
        });
        drop(manager);

        let cache = bench.cache(REVISION);
        // What a launch would start; `None` is the dynamic engine.
        let picked = || {
            let launch = cache.launch(&rom, None, Some(&app))?;
            launch.give_up();
            Some(name_of(&launch.game))
        };
        assert!(earlier.lookup(&sha).is_some(), "still there");
        assert_eq!(cache.standing(&sha), Standing::Stale);
        assert_eq!(picked(), None);

        bench.touch("fail");
        let manager = bench.automatic(REVISION);
        manager.shelve(games);
        until("building", || bench.count("started") == 2);
        assert_eq!(picked(), None, "while it builds");
        bench.touch("go");
        until("failed", || {
            matches!(manager.phase(&rom), Some(Phase::Failed(_)))
        });
        assert_eq!(picked(), None, "after its build failed");
        assert!(earlier.lookup(&sha).is_some(), "still there");

        std::fs::remove_file(bench.dir.path().join("fail")).unwrap();
        manager.request([rom.clone()]);
        until("built", || manager.phase(&rom) == Some(Phase::Ready));
        assert_eq!(picked().as_deref(), Some("native"));
        assert_eq!(
            cache.read_receipt(&sha).unwrap().identity.overlays,
            "native"
        );
        assert_eq!(earlier.lookup(&sha), None);
        let runs = std::fs::read_to_string(bench.dir.path().join("runs")).unwrap();
        assert_eq!(runs, "dynamic\nnative\nnative\n");
    }

    /// fn64-discover checks that its builder writes this file's lines.
    #[test]
    fn the_builders_own_report_is_understood() {
        const REPORT: &str = include_str!("../../../docs/samples/aot-build-report.jsonl");
        // The sample names the block clock.
        let clock = |name| format!("\"timing_revision\":\"{name}\"");
        let report = REPORT.replace(
            &clock("block"),
            &clock(fn64_boot_harness::field_replay::TIMING_REVISION),
        );
        let (stages, ends): (Vec<_>, Vec<_>) = report
            .lines()
            .partition(|line| line.contains("fn64.aot-probe.stage.v1"));
        let stages_read: Vec<_> = stages.iter().map(|line| BuildLine::parse(line)).collect();
        assert_eq!(
            stages_read,
            [None, Some(BuildLine::Compiling), Some(BuildLine::Linking)]
        );
        // Only a verdict on the game is stored.
        let failures = [
            ("not supported yet (discovery rejected)", true),
            ("the system stopped the compiler", false),
            ("compiler error", true),
        ];
        assert_eq!(ends.len(), 1 + failures.len());
        for (end, failure) in ends
            .iter()
            .zip([None].into_iter().chain(failures.map(Some)))
        {
            let status = i32::from(failure.is_some());
            let bench = Bench::new(&format!("game native\ncat $B/report\nexit {status}"));
            let report = [&stages[..], &[*end]].concat().join("\n");
            std::fs::write(bench.dir.path().join("report"), report).unwrap();
            let rom = bench.rom("a.z64", 1);
            let manager = bench.manager();
            manager.request([rom.clone()]);
            until(end, || match (manager.phase(&rom), failure) {
                (Some(Phase::Failed(reason)), Some((failure, _))) => reason.starts_with(failure),
                (phase, None) => phase == Some(Phase::Ready),
                _ => false,
            });
            let stored = bench.cache(REVISION).failure(&rom_sha256(&rom).unwrap());
            let expected = failure.is_some_and(|(_, stored)| stored);
            assert_eq!(stored.exists(), expected, "{end}");
        }
    }

    #[test]
    fn a_misfiled_native_game_is_started_at_most_once() {
        let bench = Bench::new("");
        let cache = bench.cache(REVISION);
        let publish = |sha: &str| {
            cache.own(&cache.dir(sha)).unwrap();
            let built = bench.dir.path().join("built");
            std::fs::write(&built, sha).unwrap();
            cache.publish(sha, &built, 1.0).unwrap();
            cache.executable(sha)
        };
        let app = bench.dir.path().join("fn64");
        std::fs::write(&app, "app").unwrap();
        let (wanted, other) = ("aa", "bb");
        let game = publish(wanted);
        let other_game = publish(other);

        let target = |installed, exe| {
            let launch = cache.relaunch_target(wanted, installed, exe)?;
            launch.give_up();
            Some(launch.game)
        };
        assert_eq!(target(None, Some(&app)), Some(game.clone()));
        assert_eq!(target(Some(other), Some(&other_game)), Some(game.clone()));
        assert_eq!(target(Some(wanted), Some(&game)), None);
        assert_eq!(target(Some(other), None), None, "it may be the game itself");
        assert_eq!(cache.lookup(wanted), Some(game.clone()));

        // The app started `game`, which turns out to carry `other`'s code. It
        // may have been started through a link.
        let link = bench.dir.path().join("link");
        symlink(&game, &link).unwrap();
        assert_eq!(target(Some(other), Some(&link)), None);
        assert_eq!(cache.lookup(wanted), None, "a later build can replace it");
        assert_eq!(target(None, Some(&app)), None);
        assert_eq!(cache.lookup(other), Some(other_game));
    }

    #[test]
    fn refusals_and_crashes_fail_with_a_reason_and_can_be_retried() {
        let bench = Bench::new(&format!(
            "if [ -e $B/ok ]; then game native; {BUILT}; exit 0; fi\n\
             if [ -e $B/crash ]; then echo boom >&2; exit 3; fi\n\
             echo '{{\"schema\":\"fn64.aot-probe.build.v1\",\"status\":\"refused\",\
             \"refusal\":{{\"reason\":\"discovery_rejected\"}}}}'\nexit 1"
        ));
        let rom = bench.rom("a.z64", 1);
        let manager = bench.manager();
        let fail = || {
            manager.request([rom.clone()]);
            let mut reason = String::new();
            until("failure", || match manager.phase(&rom) {
                Some(Phase::Failed(text)) => {
                    reason = text;
                    true
                }
                _ => false,
            });
            reason
        };
        assert_eq!(fail(), "not supported yet (discovery rejected)");
        std::fs::write(bench.dir.path().join("crash"), "").unwrap();
        let reason = fail();
        let log = bench
            .cache(REVISION)
            .dir(&rom_sha256(&rom).unwrap())
            .join("build.log");
        assert!(reason.contains(&log.display().to_string()), "{reason}");
        assert_eq!(std::fs::read_to_string(log).unwrap(), "boom\n");
        std::fs::write(bench.dir.path().join("ok"), "").unwrap();
        manager.request([rom.clone()]);
        until("retry", || manager.phase(&rom) == Some(Phase::Ready));
    }

    #[test]
    fn the_pool_is_bounded_and_shutdown_kills_builds_and_returns_the_rest() {
        // The builder's own child must die too, or a compile outlives its UI.
        let bench = Bench::new("echo $$ >> $B/started\nsleep 600 &\necho $! >> $B/started\nwait");
        let roms: Vec<PathBuf> = (0..8).map(|n| bench.rom(&format!("{n}.z64"), n)).collect();
        let manager = bench.manager();
        let limit = manager.effective_concurrency();
        assert!((1..=2).contains(&limit));
        manager.request(roms.clone());
        until("full pool", || bench.count("started") == 2 * limit);
        let queued = roms
            .iter()
            .filter(|rom| manager.phase(rom) == Some(Phase::Queued))
            .count();
        assert_eq!(queued, roms.len() - limit);

        assert_eq!(manager.shutdown(), roms, "every unfinished ROM is returned");
        let pids = bench.pids();
        until("builders dead", || all_gone(&pids));
        assert_eq!(bench.count("started"), 2 * limit, "nothing else started");
    }

    #[test]
    fn a_missing_engine_says_how_to_install_it() {
        let bench = Bench::new("");
        let error = Engine::open(bench.dir.path(), "absent").err().unwrap();
        assert!(error.contains("scripts/install-desktop-app.sh"), "{error}");
        let manager = AotManager::with_engine(
            bench.cache(REVISION),
            Err(error.clone()),
            bench.profile(),
            BesideGame::Hold,
            Play::Nothing,
            || {},
        );
        let rom = bench.rom("a.z64", 1);
        manager.request([rom.clone()]);
        manager.shelve(shelf(&[(&rom, Source::Played)]));
        assert_eq!(manager.unavailable().as_deref(), Some(error.as_str()));
        assert_eq!(manager.phase(&rom), None);
        assert_eq!(manager.automatic(), None, "no switch is shown");
        assert!(!bench.cache(REVISION).root.exists(), "nothing was touched");
    }

    #[test]
    fn played_and_added_games_are_built_unasked_and_found_ones_are_not() {
        let bench = Bench::new(&format!("echo $SHA >> $B/runs\ngame native\n{BUILT}"));
        let [played, added, found] = [("p", 1), ("a", 2), ("f", 3)]
            .map(|(name, fill)| bench.rom(&format!("{name}.z64"), fill));
        let games = shelf(&[
            (&played, Source::Played),
            (&added, Source::Added),
            (&found, Source::Found),
        ]);
        let manager = bench.automatic(REVISION);
        manager.shelve(games.clone());
        until("both built", || {
            [&played, &added]
                .iter()
                .all(|rom| manager.phase(rom) == Some(Phase::Ready))
        });
        until("scan", || {
            manager.phase(&found) == Some(Phase::InstantReady)
        });
        assert_eq!(bench.count("runs"), 2);
        drop(manager);

        // The next engine rebuilds them, and keeps the old build until then.
        let sha = rom_sha256(&played).unwrap();
        let old = bench.cache(REVISION).lookup(&sha).unwrap();
        let next = bench.automatic("next");
        next.shelve(games);
        until("both rebuilt", || {
            [&played, &added]
                .iter()
                .all(|rom| next.phase(rom) == Some(Phase::Ready))
        });
        assert_eq!(bench.count("runs"), 4);
        assert_eq!(bench.cache("next").lookup(&sha), Some(old), "replaced");
        assert_eq!(bench.cache(REVISION).lookup(&sha), None);
    }

    #[test]
    fn a_failure_waits_for_a_new_engine_or_the_player_and_keeps_the_old_build() {
        let bench = Bench::new(&format!(
            "echo x >> $B/runs\n[ -e $B/fail ] && exit 3\ngame native\n{BUILT}"
        ));
        let rom = bench.rom("a.z64", 1);
        let sha = rom_sha256(&rom).unwrap();
        let games = shelf(&[(&rom, Source::Played)]);
        let settle = |manager: &AotManager, runs: usize, ready: bool| {
            until("settled", || match manager.phase(&rom) {
                Some(Phase::Ready) => ready,
                Some(Phase::Failed(_)) => !ready,
                _ => false,
            });
            // Asking the policy again must change nothing.
            manager.shelve(games.clone());
            manager.set_automatic(false).unwrap();
            manager.set_automatic(true).unwrap();
            std::thread::sleep(2 * PLAY_POLL);
            assert_eq!(bench.count("runs"), runs);
        };
        let manager = bench.automatic("first");
        manager.shelve(games.clone());
        settle(&manager, 1, true);
        bench.touch("fail");
        let manager = bench.automatic("second");
        manager.shelve(games.clone());
        settle(&manager, 2, false);
        assert!(bench.cache("first").lookup(&sha).is_some(), "still there");
        let manager = bench.automatic("second");
        manager.shelve(games.clone());
        settle(&manager, 2, false);
        manager.request([rom.clone()]);
        until("retried", || bench.count("runs") == 3);
        settle(&manager, 3, false);
        std::fs::remove_file(bench.dir.path().join("fail")).unwrap();
        let manager = bench.automatic("third");
        manager.shelve(games.clone());
        settle(&manager, 4, true);
        assert_eq!(bench.cache("second").standing(&sha), Standing::Stale);
    }

    #[test]
    fn a_game_in_another_window_ends_a_build_which_starts_over_afterwards() {
        let bench = Bench::new(&format!("{WAIT}game native\n{BUILT}"));
        let rom = bench.rom("a.z64", 1);
        let manager = bench.automatic(REVISION);
        manager.shelve(shelf(&[(&rom, Source::Played)]));
        until("started", || bench.count("started") == 2);
        let game = bench.lease();
        until("gone", || all_gone(&bench.pids()));
        bench.touch("go");
        std::thread::sleep(2 * PLAY_POLL);
        assert_eq!(manager.phase(&rom), Some(Phase::Queued));
        assert_eq!(bench.count("started"), 2);
        drop(game);
        until("ready", || manager.phase(&rom) == Some(Phase::Ready));
    }

    /// Two copies of one game are one build, so the lock is per digest.
    #[test]
    fn a_home_build_gives_way_to_the_drawer_of_a_running_game() {
        let bench = Bench::new(&format!("{WAIT}game native\n{BUILT}"));
        let [rom, twin] = ["a.z64", "copy.z64"].map(|name| bench.rom(name, 1));
        let home = bench.automatic(REVISION);
        home.shelve(shelf(&[(&rom, Source::Added)]));
        until("home build", || bench.count("started") == 2);
        let _playing = bench.lease();
        let drawer = bench.beside_a_game(BesideGame::Hold);
        drawer.request([twin.clone()]);
        until("drawer build", || bench.count("started") == 4);
        assert_eq!(home.phase(&rom), Some(Phase::Queued));
        bench.touch("go");
        until("built", || drawer.phase(&twin) == Some(Phase::TrialQueued));
    }

    #[test]
    fn a_match_run_from_one_window_stops_the_builds_of_all() {
        let bench = Bench::new(&format!("{WAIT}game native\n{BUILT}"));
        let [asked, played] = [("a", 1), ("b", 2)].map(|(name, fill)| bench.rom(name, fill));
        let room = bench.automatic(REVISION);
        let peer = bench.automatic(REVISION);
        peer.request([asked.clone()]);
        until("started", || bench.count("started") == 2);
        room.set_play(Play::Match);
        // The policy value that lets builds run beside a solo game. Its own
        // game is not the match.
        let _playing = bench.lease();
        let solo = bench.beside_a_game(BesideGame::Background);
        solo.shelve(shelf(&[(&played, Source::Played)]));
        until("stopped", || all_gone(&bench.pids()));
        until("queued", || solo.phase(&played) == Some(Phase::Queued));
        std::thread::sleep(2 * PLAY_POLL);
        assert_eq!(peer.phase(&asked), Some(Phase::Queued), "requests too");
        assert_eq!(bench.count("started"), 2);
        room.set_play(Play::Nothing);
        bench.touch("go");
        until("both", || {
            let built = Some(Phase::TrialQueued);
            peer.phase(&asked) == built && solo.phase(&played) == built
        });
    }

    #[test]
    fn nothing_starts_when_nobody_can_tell_whether_a_match_runs() {
        let bench = Bench::new(&format!("{WAIT}game native\n{BUILT}"));
        let rom = bench.rom("a.z64", 1);
        std::fs::create_dir(bench.dir.path().join("match.lock")).unwrap();
        let manager = bench.manager();
        manager.request([rom.clone()]);
        std::thread::sleep(2 * PLAY_POLL);
        assert_eq!(manager.phase(&rom), Some(Phase::Queued));
        assert_eq!(bench.count("started"), 0);
    }

    #[test]
    fn the_switch_ends_automatic_builds_in_every_window() {
        let bench = Bench::new(&format!("{WAIT}game native\n{BUILT}"));
        let [auto, asked] = [("a", 1), ("b", 2)].map(|(name, fill)| bench.rom(name, fill));
        // Auto resolves to 1 slot on <8-core hosts (e.g. ubuntu-latest), which
        // would let `asked` preempt and kill `auto` before `one.set_automatic(false)`.
        bench
            .profile()
            .set_build_concurrency(BuildConcurrency::Two)
            .unwrap();
        let one = bench.automatic(REVISION);
        let other = bench.automatic(REVISION);
        other.shelve(shelf(&[(&auto, Source::Played)]));
        until("started", || bench.count("started") == 2);
        let automatic = bench.pids();
        other.request([asked.clone()]);
        until("both started", || bench.count("started") == 4);
        assert!(
            !all_gone(&automatic),
            "automatic build must still be running alongside the requested build"
        );
        one.set_automatic(false).unwrap();
        until("killed", || all_gone(&automatic));
        assert_eq!(other.automatic(), Some(false));
        assert_eq!(other.phase(&auto), Some(Phase::InstantReady));
        bench.touch("go");
        until("request", || other.phase(&asked) == Some(Phase::Ready));
        assert_eq!(bench.count("started"), 4);

        // Not saved, so nothing changed, and nothing outlasts the failure.
        let file = bench.dir.path().join("fn64.toml");
        std::fs::write(&file, "native = [").unwrap();
        assert!(one.set_automatic(true).is_err());
        assert_eq!(one.automatic(), Some(false));
        std::fs::remove_file(file).unwrap();
        other.set_automatic(false).unwrap();
        one.shelve(shelf(&[(&auto, Source::Played)]));
        until("scan", || !one.shared.state().working());
        std::thread::sleep(2 * PLAY_POLL);
        assert_eq!(one.phase(&auto), Some(Phase::InstantReady));
        assert_eq!(bench.count("started"), 4);
    }

    #[test]
    fn the_switch_cancels_queued_automatic_builds_on_four_core_auto_hosts() {
        let bench = Bench::new(&format!("{WAIT}game native\n{BUILT}"));
        let [auto, asked] = [("a", 1), ("b", 2)].map(|(name, fill)| bench.rom(name, fill));
        let make_4_core = || {
            let root = bench.dir.path();
            let engine_dir = bench.engine_dir();
            let engine = Engine {
                discover_bin: engine_dir.join(BUILDER),
                shell_jsonl: engine_dir.join(HOST_RECORDS),
                rlib_dir: engine_dir.join("target").join("release").join("deps"),
                dir: engine_dir,
                toolchain_bin: PathBuf::from("/usr/bin"),
                free_space_floor: 1,
                free_space: |_| Ok(1),
                trial_patience: Duration::from_secs(3600),
                _in_use_lock: None,
            };
            AotManager::with_engine_paths_and_cores(
                bench.cache(REVISION),
                ProfilePaths::resolve(Some(root)),
                Ok(engine),
                bench.profile(),
                BesideGame::Hold,
                Play::Nothing,
                4,
                || {},
            )
        };
        let one = make_4_core();
        let other = make_4_core();
        assert_eq!(other.effective_concurrency(), 1);
        other.shelve(shelf(&[(&auto, Source::Played)]));
        until("auto started", || bench.count("started") == 2);
        let automatic = bench.pids();
        other.request([asked.clone()]);
        until("asked preempted auto", || {
            bench.count("started") == 4
                && all_gone(&automatic)
                && other.phase(&auto) == Some(Phase::Queued)
        });
        one.set_automatic(false).unwrap();
        until("other observed switch off", || {
            other.automatic() == Some(false) && other.phase(&auto) == Some(Phase::InstantReady)
        });
        bench.touch("go");
        until("request finished", || other.phase(&asked) == Some(Phase::Ready));
        assert_eq!(bench.count("started"), 4);
    }

    /// Not a test: the process a closed game leaves behind.
    #[test]
    #[ignore = "a child process of another test"]
    fn finisher() {
        if let Some(dir) = std::env::var_os(HOST_DIR).map(PathBuf::from) {
            let manager = manager_in(&dir, REVISION, BesideGame::Hold, Play::Nothing);
            manager.finish(dir.join("a.z64"));
        }
    }

    /// Not a test: a game's process that ends and leaves [`finisher`].
    #[test]
    #[ignore = "a child process of another test"]
    fn closed_game() {
        if std::env::var_os(HOST_DIR).is_some() {
            let args = ["--exact", "aot_manager::tests::finisher", "--ignored"];
            crate::finishing::detached(&std::env::current_exe().unwrap(), &args.map(Into::into))
                .spawn()
                .unwrap();
        }
    }

    /// Killed when a test fails before it ended.
    struct Finisher(libc::pid_t);

    impl Drop for Finisher {
        fn drop(&mut self) {
            // SAFETY: kill(2) takes no pointers.
            unsafe { libc::kill(self.0, libc::SIGKILL) };
        }
    }

    /// The player may only ever start games from scripts, one after another.

    #[test]
    fn a_closed_games_build_outlives_it_and_ends_when_it_must() {
        for end in ["done", "game", "match", "off", "stop"] {
            let bench = Bench::new(&format!(
                "echo $PPID >> $B/started\n{WAIT}game native\n{BUILT}"
            ));
            let rom = bench.rom("a.z64", 1);
            let game = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "aot_manager::tests::closed_game", "--ignored"])
                .env(HOST_DIR, bench.dir.path())
                .stdout(Stdio::null())
                .status();
            assert!(game.unwrap().success());
            until("started", || bench.count("started") == 3);
            let pids = bench.pids();
            let finisher = Finisher(pids[0].parse().unwrap());
            // SAFETY: getsid(2) takes no pointers.
            let session = unsafe { libc::getsid(finisher.0) };
            assert_eq!(session, finisher.0, "no terminal can end it");
            assert!(!in_background(&pids[1]), "the pace without a game");

            let home = bench.automatic(REVISION);
            let mut playing = None;
            match end {
                "done" => bench.touch("go"),
                "game" => playing = Some(bench.lease()),
                "match" => playing = Some(bench.profile().enter(Play::Match).unwrap()),
                "off" => home.set_automatic(false).unwrap(),
                _ => {
                    // The home window shows it, though another process builds.
                    home.shelve(shelf(&[(&rom, Source::Played)]));
                    until("shown", || home.phase(&rom) == Some(Phase::Discovering));
                    home.stop(&rom);
                    assert_eq!(home.phase(&rom), Some(Phase::InstantReady));
                }
            }
            until(end, || all_gone(&pids));
            std::mem::forget(finisher);
            drop(playing);
            std::thread::sleep(2 * PLAY_POLL);
            assert_eq!(bench.count("started"), 3, "{end}: nobody starts it again");
            let sha = rom_sha256(&rom).unwrap();
            let built = bench.cache(REVISION).standing(&sha) == Standing::Current;
            assert_eq!(built, end == "done", "{end}");
        }
    }

    #[test]
    fn a_closed_games_build_does_not_start_beside_another_game() {
        let bench = Bench::new(&format!("{WAIT}game native\n{BUILT}"));
        let rom = bench.rom("a.z64", 1);
        // So a build that did start would end.
        bench.touch("go");
        let _playing = bench.lease();
        manager_in(
            bench.dir.path(),
            REVISION,
            BesideGame::Background,
            Play::Nothing,
        )
        .finish(rom);
        assert_eq!(bench.count("started"), 0);
    }

    #[test]
    fn a_closed_games_build_does_not_come_back_after_a_short_game() {
        let bench = Bench::new(&format!("{WAIT}game native\n{BUILT}"));
        let rom = bench.rom("a.z64", 1);
        let closed = bench.automatic(REVISION);
        std::thread::scope(|scope| {
            let finish = scope.spawn(|| closed.finish(rom.clone()));
            until("started", || bench.count("started") == 2);
            {
                // The game is over before the build's thread can end.
                let mut state = closed.shared.state();
                let game = bench.lease();
                closed.shared.advance(&mut state);
                drop(game);
                closed.shared.advance(&mut state);
            }
            let came_back = || bench.count("started") > 2;
            until("over", || finish.is_finished() || came_back());
            bench.touch("go");
            finish.join().unwrap();
        });
        until("gone", || all_gone(&bench.pids()));
        assert_eq!(bench.count("started"), 2);
    }

    #[test]
    fn a_stopped_build_waits_until_it_is_asked_for() {
        let bench = Bench::new(&format!("{WAIT}game native\n{BUILT}"));
        let rom = bench.rom("a.z64", 1);
        let games = shelf(&[(&rom, Source::Played)]);
        let manager = bench.automatic(REVISION);
        manager.shelve(games.clone());
        until("started", || bench.count("started") == 2);
        // Would otherwise take over.
        let other = bench.automatic(REVISION);
        other.shelve(games.clone());
        let sha = rom_sha256(&rom).unwrap();
        let lock = bench.cache(REVISION).dir(&sha).join(BUILD_LOCK);
        until("both at the lock", || {
            other.phase(&rom) == Some(Phase::Discovering) && times_open(&lock) == 2
        });
        // Between opening it and waiting for it, nothing touches the disk.
        std::thread::sleep(PLAY_POLL);
        manager.stop(&rom);
        until("gone", || all_gone(&bench.pids()));
        until("nor there", || !other.shared.state().working());
        assert_eq!(other.phase(&rom), Some(Phase::InstantReady));

        manager.shelve(games);
        manager.set_automatic(true).unwrap();
        std::thread::sleep(2 * PLAY_POLL);
        assert_eq!(manager.phase(&rom), Some(Phase::InstantReady));
        assert_eq!(bench.count("started"), 2);
        bench.touch("go");
        manager.request([rom.clone()]);
        until("ready", || manager.phase(&rom) == Some(Phase::Ready));
        manager.stop(&rom);
        assert_eq!(manager.phase(&rom), Some(Phase::Ready), "too late");
    }

    /// The interleavings closed in [`Shared::lock`]: something holds the lock
    /// for an instant while an old "stop" is in it, and a Stop arrives between
    /// the request and the build's turn.
    #[test]
    fn the_later_of_stop_and_compile_wins_while_a_build_waits_for_its_turn() {
        let bench = Bench::new(&format!("{WAIT}game native\n{BUILT}"));
        let rom = bench.rom("a.z64", 1);
        let sha = rom_sha256(&rom).unwrap();
        let cache = bench.cache(REVISION);
        let hold = || {
            let lock = cache.lock_file(&sha, BUILD_LOCK).unwrap();
            lock.lock().unwrap();
            lock
        };
        let text = || std::fs::read_to_string(cache.dir(&sha).join(BUILD_LOCK)).unwrap();
        let [manager, peer] = [(); 2].map(|()| bench.automatic(REVISION));

        let held = hold();
        cache.ask_to_stop(&sha).unwrap();
        manager.shelve(shelf(&[(&rom, Source::Played)]));
        until("waits", || manager.phase(&rom) == Some(Phase::Discovering));
        std::thread::sleep(PLAY_POLL);
        assert_eq!(text(), "stop", "nobody asked for this build");
        manager.request([rom.clone()]);
        until("asked for", || text().is_empty());
        peer.stop(&rom);
        until("asked to stop", || text() == "stop");
        drop(held);
        until("stopped", || !manager.shared.state().working());
        assert_eq!(manager.phase(&rom), Some(Phase::InstantReady));

        let held = hold();
        assert_eq!(text(), "stop");
        manager.request([rom.clone()]);
        until("asked for again", || text().is_empty());
        drop(held);
        bench.touch("go");
        until("ready", || manager.phase(&rom) == Some(Phase::Ready));
    }

    /// The interleaving closed in [`Shared::wait_for_stops`].
    #[test]
    fn a_stop_does_not_reach_a_build_asked_for_after_it() {
        const STOPPER: &str = "stopper";
        let bench = Bench::new(&format!("{WAIT}game native\n{BUILT}"));
        let rom = bench.rom("a.z64", 1);
        // Holds `stop` up between its two halves.
        let [stopped, go_on] = [(); 2].map(|()| Arc::new(std::sync::Barrier::new(2)));
        let halves = [Arc::clone(&stopped), Arc::clone(&go_on)];
        let manager = manager_with(
            bench.dir.path(),
            bench.cache(REVISION),
            BesideGame::Hold,
            Play::Nothing,
            move || {
                if std::thread::current().name() == Some(STOPPER) {
                    for half in &halves {
                        half.wait();
                    }
                }
            },
        );
        manager.request([rom.clone()]);
        until("started", || bench.count("started") == 2);
        let early = std::thread::scope(|scope| {
            std::thread::Builder::new()
                .name(STOPPER.to_owned())
                .spawn_scoped(scope, || manager.stop(&rom))
                .unwrap();
            stopped.wait();
            manager.request([rom.clone()]);
            std::thread::sleep(2 * PLAY_POLL);
            let early = bench.count("started");
            go_on.wait();
            early
        });
        assert_eq!(early, 2, "the Stop goes first");
        until("started again", || bench.count("started") == 4);
        until("told", || manager.shared.state().stops == 0);
        std::thread::sleep(2 * PLAY_POLL);
        bench.touch("go");
        until("ready", || manager.phase(&rom) == Some(Phase::Ready));
        assert_eq!(bench.count("started"), 4);
    }

    /// The interleaving closed in [`Shared::compile`]: a build is cancelled
    /// while it waits for the publish lock.
    #[test]
    fn a_build_cancelled_while_it_waits_to_publish_is_not_published() {
        for end in ["off", "match", "solo", "stop", "nothing"] {
            let bench = Bench::new(&format!("game native\n{BUILT}"));
            let rom = bench.rom("a.z64", 1);
            let sha = rom_sha256(&rom).unwrap();
            let cache = bench.cache(REVISION);
            let launching = cache.lock_file(&sha, PUBLISH_LOCK).unwrap();
            launching.lock().unwrap();
            let [manager, peer] = [(); 2].map(|()| bench.automatic(REVISION));
            manager.shelve(shelf(&[(&rom, Source::Played)]));
            until("staged", || {
                let mut files = std::fs::read_dir(cache.dir(&sha)).unwrap().flatten();
                files.any(|file| file.path().join("game.json").exists())
            });
            let _playing = (end == "solo").then(|| bench.lease());
            match end {
                "off" => peer.set_automatic(false).unwrap(),
                "match" => peer.set_play(Play::Match),
                "stop" => peer.stop(&rom),
                _ => {}
            }
            if end == "nothing" {
                std::thread::sleep(PLAY_POLL);
                assert_eq!(cache.lookup(&sha), None);
                drop(launching);
                until("ready", || manager.phase(&rom) == Some(Phase::Ready));
                continue;
            }
            // Without the lock ever being free.
            until("ended", || !manager.shared.state().working());
            drop(launching);
            std::thread::sleep(PLAY_POLL);
            assert_eq!(cache.lookup(&sha), None, "{end}");
        }
    }

    /// The same, when the lock becomes free before the watching thread has
    /// looked: here there is none, so only the build itself can.
    #[test]
    fn a_build_looks_again_once_it_may_publish() {
        let bench = Bench::new(&format!("game native\n{BUILT}"));
        let rom = bench.rom("a.z64", 1);
        let sha = rom_sha256(&rom).unwrap();
        let cache = bench.cache(REVISION);
        let launching = cache.lock_file(&sha, PUBLISH_LOCK).unwrap();
        launching.lock().unwrap();
        let manager = bench.automatic(REVISION);
        manager.shared.state().watching = true;
        manager.shelve(shelf(&[(&rom, Source::Played)]));
        until("staged", || {
            let mut files = std::fs::read_dir(cache.dir(&sha)).unwrap().flatten();
            files.any(|file| file.path().join("game.json").exists())
        });
        bench.profile().set_automatic(false).unwrap();
        drop(launching);
        until("ended", || !manager.shared.state().working());
        assert_eq!(cache.lookup(&sha), None);
    }

    #[test]
    fn only_the_compilers_own_verdict_outlasts_the_process() {
        for (end, reason, recorded) in [
            ("exit 3", "compiler error", true),
            ("touch $B/full; exit 3", "GB free", false),
            ("kill -9 $$", "stopped the compiler", false),
            (
                r#"echo '{"schema":"fn64.aot-probe.build.v1","status":"interrupted"}'; exit 1"#,
                "stopped the compiler",
                false,
            ),
        ] {
            // Removing one of a file's two names changes the file's ctime, so the
            // name outside the scratch folder tells when that was cleared.
            let bench = Bench::new(&format!(
                "echo x >> $B/runs\necho x > $TMPDIR/d; ln -f $TMPDIR/d $B/cleared\n{end}"
            ));
            let rom = bench.rom("a.z64", 1);
            let sha = rom_sha256(&rom).unwrap();
            let cache = bench.cache(REVISION);
            for run in 1..=2 {
                remove_if_there(&bench.dir.path().join("full")).unwrap();
                let manager = bench.automatic(REVISION);
                manager.shelve(shelf(&[(&rom, Source::Played)]));
                if recorded {
                    until("recorded", || cache.failure(&sha).exists());
                }
                until("failed", || match manager.phase(&rom) {
                    Some(Phase::Failed(text)) => text.contains(reason),
                    _ => false,
                });
                if recorded {
                    let changed = |path: &Path| {
                        let data = std::fs::metadata(path).unwrap();
                        (data.ctime(), data.ctime_nsec())
                    };
                    let cleared = changed(&bench.dir.path().join("cleared"));
                    let record = changed(&cache.failure(&sha));
                    assert!(cleared <= record, "it makes room first");
                }
                manager.shelve(shelf(&[(&rom, Source::Played)]));
                std::thread::sleep(PLAY_POLL);
                let runs = if recorded { 1 } else { run };
                assert_eq!(bench.count("runs"), runs, "{end}");
                assert_eq!(cache.failure(&sha).exists(), recorded, "{end}");
                assert!(!cache.scratch(&sha).exists());
            }
        }
    }

    #[test]
    fn nothing_is_built_on_a_nearly_full_disk() {
        let bench = Bench::new(&format!("echo x >> $B/runs\ngame native\n{BUILT}"));
        let rom = bench.rom("a.z64", 1);
        let free = free_space(bench.dir.path()).unwrap();
        assert!(free > 0);
        for (free_space_floor, built) in [(free.saturating_mul(2), false), (0, true)] {
            let engine_dir = bench.engine_dir();
            let engine = Engine {
                discover_bin: engine_dir.join(BUILDER),
                shell_jsonl: engine_dir.join(HOST_RECORDS),
                rlib_dir: engine_dir.join("target").join("release").join("deps"),
                dir: engine_dir,
                toolchain_bin: PathBuf::from("/usr/bin"),
                free_space_floor,
                free_space,
                trial_patience: TRIAL_PATIENCE,
                _in_use_lock: None,
            };
            let manager = AotManager::with_engine(
                bench.cache(REVISION),
                Ok(engine),
                bench.profile(),
                BesideGame::Hold,
                Play::Nothing,
                || {},
            );
            manager.shelve(shelf(&[(&rom, Source::Played)]));
            until("over", || match manager.phase(&rom) {
                Some(Phase::Failed(reason)) => !built && reason.contains("GB free"),
                phase => built && phase == Some(Phase::Ready),
            });
            assert_eq!(bench.count("runs"), usize::from(built));
            let sha = rom_sha256(&rom).unwrap();
            assert!(!bench.cache(REVISION).failure(&sha).exists());
        }
    }

    fn in_background(pid: &str) -> bool {
        if cfg!(target_os = "macos") {
            // Priority 4 is the background band, on efficiency cores.
            ps("pri", pid) == "4"
        } else {
            ps("nice", pid) == "19"
        }
    }

    #[test]
    fn what_a_dead_builder_leaves_running_dies_before_the_build_ends() {
        // Its child holds the output pipe open, or lets go of it.
        for output in ["", ">/dev/null"] {
            for end in ["kill -9 $$", &format!("game native\n{BUILT}")] {
                let bench = Bench::new(&format!(
                    "(while [ ! -e $B/over ]; do sleep 0.01; done; echo x > $B/survived) \
                     {output} 2>&1 &\necho $! >> $B/started\n{end}"
                ));
                let rom = bench.rom("a.z64", 1);
                let manager = bench.manager();
                manager.request([rom.clone()]);
                until("over", || {
                    matches!(manager.phase(&rom), Some(Phase::Failed(_) | Phase::Ready))
                });
                bench.touch("over");
                // A killed process can take a while to go, but does nothing.
                until("gone", || all_gone(&bench.pids()));
                assert_eq!(bench.count("survived"), 0, "{output:?} {end}");
            }
        }
    }

    #[test]
    fn a_builder_that_closed_its_output_can_still_be_stopped() {
        let bench = Bench::new("echo $$ >> $B/started\nexec >&-\nexec sleep 600");
        let rom = bench.rom("a.z64", 1);
        let manager = bench.manager();
        manager.request([rom.clone()]);
        until("started", || bench.count("started") == 1);
        // Long enough for the end of the output to be noticed.
        std::thread::sleep(PLAY_POLL);
        manager.set_play(Play::Match);
        until("gone", || all_gone(&bench.pids()));
        assert_eq!(manager.phase(&rom), Some(Phase::Queued));
    }

    #[test]
    fn a_game_in_this_process_shares_the_machine_only_as_the_policy_says() {
        let bench = Bench::new(&format!("{WAIT}game native\n{BUILT}"));
        let [current, other] = [("a", 1), ("b", 2)].map(|(n, fill)| bench.rom(n, fill));
        let games = shelf(&[(&current, Source::Played), (&other, Source::Played)]);
        let host = |beside_game, play| {
            let manager = manager_in(bench.dir.path(), REVISION, beside_game, play);
            manager.shelve(games.clone());
            until("scan", || manager.phase(&other).is_some());
            manager
        };
        for (beside_game, play) in [
            (BesideGame::Hold, Play::Solo),
            (BesideGame::Background, Play::Match),
        ] {
            let held = host(beside_game, play);
            std::thread::sleep(2 * PLAY_POLL);
            // Not queued either, so the player can still ask.
            assert_eq!(held.phase(&current), Some(Phase::InstantReady));
            assert_eq!(bench.count("started"), 0);
        }

        let manager = host(BesideGame::Background, Play::Solo);
        until("started", || bench.count("started") == 2);
        assert_eq!(manager.phase(&other), Some(Phase::Queued), "one at a time");
        assert_eq!(manager.phase(&current), Some(Phase::Discovering));
        for pid in bench.pids() {
            // The kernel may raise a process for an instant as it wakes.
            until("in the background", || in_background(&pid));
        }
        bench.touch("go");
        until("both", || manager.phase(&other) == Some(Phase::TrialQueued));
        assert_eq!(manager.phase(&current), Some(Phase::TrialQueued));
    }

    #[test]
    fn a_request_goes_first_and_survives_the_switch_that_ends_the_rest() {
        let bench = Bench::new(&format!("{WAIT}game native\n{BUILT}"));
        let roms: Vec<PathBuf> = (0..6).map(|n| bench.rom(&format!("{n}.z64"), n)).collect();
        let manager = bench.automatic(REVISION);
        let games: Vec<_> = roms.iter().map(|rom| (rom, Source::Added)).collect();
        let limit = manager.effective_concurrency();
        manager.shelve(shelf(&games));
        until("full pool", || bench.count("started") == 2 * limit);
        let automatic = bench.pids();
        let asked = roms.last().unwrap();
        manager.request([asked.clone()]);
        until("request started", || {
            bench.count("started") == 2 * limit + 2
        });
        let running = roms
            .iter()
            .filter(|rom| manager.phase(rom) == Some(Phase::Discovering))
            .count();
        assert_eq!(running, limit, "it took one automatic build's place");

        manager.set_automatic(false).unwrap();
        until("automatic builds forgotten", || {
            let forgotten = |rom: &PathBuf| manager.phase(rom) == Some(Phase::InstantReady);
            roms[..5].iter().all(forgotten)
        });
        until("automatic builds killed", || all_gone(&automatic));
        assert_eq!(manager.phase(asked), Some(Phase::Discovering));
        assert_eq!(manager.automatic(), Some(false));
        bench.touch("go");
        until("request done", || {
            manager.phase(asked) == Some(Phase::Ready)
        });
        assert_eq!(bench.count("started"), 2 * limit + 2, "nothing else ran");

        manager.set_automatic(true).unwrap();
        until("switched on again", || {
            roms.iter()
                .all(|rom| manager.phase(rom) == Some(Phase::Ready))
        });
    }

    const HOST_DIR: &str = "AOT_TEST_HOST_DIR";
    const HOST_REPLACES_ITSELF: &str = "AOT_TEST_HOST_REPLACES_ITSELF";
    const RESTARTED: &str = "AOT_TEST_RESTARTED";

    /// Not a test: the process that dies in the next one.
    #[test]
    #[ignore = "a child process of another test"]
    fn build_host() {
        let Some(dir) = std::env::var_os(HOST_DIR).map(PathBuf::from) else {
            return;
        };
        let manager = manager_in(&dir, REVISION, BesideGame::Hold, Play::Nothing);
        manager.shelve(shelf(&[(&dir.join("a.z64"), Source::Played)]));
        if std::env::var_os(HOST_REPLACES_ITSELF).is_some() {
            until("shard", || dir.join("shard-done").exists());
            let error = Command::new("/bin/sleep").arg("600").exec();
            panic!("cannot replace the host: {error}");
        }
        std::thread::sleep(Duration::from_secs(600));
    }

    /// Starts [`build_host`], and kills it when dropped.
    struct Host(std::process::Child);

    impl Host {
        fn command(bench: &Bench) -> Command {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", "aot_manager::tests::build_host", "--ignored"])
                .env(HOST_DIR, bench.dir.path())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            command
        }

        fn start(bench: &Bench, replaces_itself: bool) -> Self {
            let mut command = Self::command(bench);
            if replaces_itself {
                command.env(HOST_REPLACES_ITSELF, "1");
            }
            Self(command.spawn().unwrap())
        }
    }

    impl Drop for Host {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn a_killed_hosts_build_leaves_no_process() {
        let bench = Bench::new(WAIT);
        bench.rom("a.z64", 1);
        let host = Host::start(&bench, false);
        until("started", || bench.count("started") == 2);
        drop(host);
        until("gone", || all_gone(&bench.pids()));
    }

    /// Play replaces the home window's process, and short sessions depend on
    /// what the build had finished by then.
    #[test]
    fn a_replaced_hosts_build_dies_and_its_successor_reuses_its_shards() {
        let bench = Bench::new(&format!(
            "S=$TMPDIR/{SHARD_CACHE}\n\
             if [ -e $S/shard ]; then\n\
             ls $TMPDIR >> $B/seen; ls -A $S >> $B/seen; game native; {BUILT}; exit 0; fi\n\
             mkdir -p $S/.staging-1 $TMPDIR/half-linked\necho done > $S/shard\n\
             echo $$ >> $B/started\nsleep 600 &\necho $! >> $B/started\n\
             touch $B/shard-done\nwait"
        ));
        let rom = bench.rom("a.z64", 1);
        let mut host = Host::start(&bench, true);
        until("shard", || bench.dir.path().join("shard-done").exists());
        let pids = bench.pids();
        until("gone", || all_gone(&pids));
        assert!(host.0.try_wait().unwrap().is_none(), "the new image runs");

        let game = bench.beside_a_game(BesideGame::Background);
        game.shelve(shelf(&[(&rom, Source::Played)]));
        until("built", || game.phase(&rom) == Some(Phase::TrialQueued));
        let seen = std::fs::read_to_string(bench.dir.path().join("seen")).unwrap();
        assert_eq!(seen, format!("{SHARD_CACHE}\nshard\n"), "only whole shards");
        let cache = bench.cache(REVISION);
        let sha = rom_sha256(&rom).unwrap();
        assert!(!cache.scratch(&sha).exists(), "published: no longer needed");
        let mut left: Vec<_> = std::fs::read_dir(cache.dir(&sha))
            .unwrap()
            .map(|file| file.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        let game = format!("fn64-{sha}");
        let receipt = format!("{game}.json");
        assert_eq!(
            left,
            [BUILD_LOCK, "build.log", &game, &receipt, PUBLISH_LOCK]
        );
    }

    #[test]
    fn tidying_removes_only_dead_builds_leftovers_inside_the_cache() {
        let bench = Bench::new("");
        let cache = bench.cache(REVISION);
        let [dead, busy, link, link_legacy] = ["a", "b", "c", "d"].map(|digit| digit.repeat(64));
        let outside = bench.dir.path().join("saves");
        let folder = |path: PathBuf| {
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("file"), "x").unwrap();
            path
        };
        let kept = [
            folder(cache.dir(&busy).join(".b-1-0")),
            folder(cache.dir(&busy).join(".build-1-0")),
            folder(cache.scratch_for_revision(&dead).join(SHARD_CACHE)),
            folder(cache.dir("not a digest").join(".b-1-0")),
            folder(outside.join(".b-1-0")),
        ];
        let removed = [
            folder(cache.dir(&dead).join(".b-1-0")),
            folder(cache.dir(&dead).join(".build-1-0")),
            // Legacy per-game `scratch/` folder from older builds is swept cleanly.
            folder(
                cache
                    .legacy_scratch(&dead)
                    .join(REVISION)
                    .join("fn64-rom-recompile-rlib-cache-v1"),
            ),
            // Nobody may ever build this game again.
            folder(cache.scratch(&dead).join("old engine")),
            folder(cache.scratch_for_revision(&dead).join("half-linked")),
            folder(cache.root.join("scratch")),
        ];
        std::fs::create_dir_all(cache.dir(&link_legacy)).unwrap();
        symlink(&outside, cache.dir(&link)).unwrap();
        symlink(&outside, cache.dir(&dead).join(".b-2-0")).unwrap();
        symlink(&outside, cache.legacy_scratch(&link_legacy)).unwrap();
        let lock = cache.lock_file(&busy, BUILD_LOCK).unwrap();
        lock.try_lock().unwrap();
        cache.sweep().unwrap();
        for path in kept {
            assert!(path.join("file").exists(), "{}", path.display());
        }
        for path in removed {
            assert!(!path.exists(), "{}", path.display());
        }
        assert!(!exists(&cache.legacy_scratch(&link_legacy)).unwrap());
        // Without a cache there is nothing to do.
        let absent = bench.dir.path().join("absent");
        Cache::new(absent, "").sweep().unwrap();
    }

    #[test]
    fn a_link_in_the_cache_is_never_followed_to_write_or_delete() {
        for level in [
            "root", "game", "scratch", "revision", "shards", "log", "failure", "lock", "trial",
            "tried",
        ] {
            let bench = Bench::new(&format!("[ -e $B/fail ] && exit 3\ngame x\n{BUILT}"));
            let rom = bench.rom("a.z64", 1);
            let sha = rom_sha256(&rom).unwrap();
            let cache = bench.cache(REVISION);
            let outside = bench.dir.path().join("saves");
            let scratch = cache.scratch_for_revision(&sha);
            let (link, victim, followed) = match level {
                "root" => (cache.root.clone(), "scratch/data", false),
                "game" => (cache.dir(&sha), ".b-old/data", false),
                "scratch" => (cache.scratch(&sha), "slot/data", false),
                "revision" => (scratch, "slot/data", false),
                "shards" => (scratch.join(SHARD_CACHE), "slot/data", false),
                "log" => (cache.dir(&sha).join("build.log"), "save", true),
                "failure" => (cache.failure(&sha), "save", true),
                "trial" => (cache.dir(&sha).join("trial.log"), "save", true),
                "tried" => (cache.trial_file(&sha), "save", true),
                _ => (cache.dir(&sha).join(BUILD_LOCK), "save", false),
            };
            let victim = outside.join(victim);
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::fs::create_dir_all(victim.parent().unwrap()).unwrap();
            std::fs::write(&victim, "KEEP").unwrap();
            let target = if victim.ends_with("save") {
                &victim
            } else {
                &outside
            };
            symlink(target, &link).unwrap();
            if level == "failure" {
                bench.touch("fail");
            }
            let _ = cache.sweep();
            let manager = bench.automatic(REVISION);
            manager.shelve(shelf(&[(&rom, Source::Played)]));
            until(level, || match manager.phase(&rom) {
                Some(Phase::Ready) => true,
                Some(Phase::Failed(reason)) => {
                    // Files are replaced; a linked folder is named and left.
                    assert!(followed || reason.contains("cannot"), "{reason}");
                    true
                }
                _ => false,
            });
            assert_eq!(
                manager.phase(&rom) == Some(Phase::Ready),
                ["log", "trial", "tried"].contains(&level),
                "{level}"
            );
            manager.shutdown();
            assert_eq!(std::fs::read(&victim).unwrap(), b"KEEP", "{level}");
        }
    }

    /// The interleaving [`Cache::publish`] closes: a launch verified the old
    /// build, and another engine's is published before the launch becomes it.
    #[test]
    fn a_build_cannot_be_replaced_between_its_check_and_its_launch() {
        let bench = Bench::new("");
        let [old, new] = ["old", "new"].map(|revision| bench.cache(revision));
        let sha = "a".repeat(64);
        old.own(&old.dir(&sha)).unwrap();
        let built = |text: &str| {
            let file = bench.dir.path().join(text);
            std::fs::write(&file, text).unwrap();
            file
        };
        old.publish(&sha, &built("one"), 1.0).unwrap();
        let app = bench.dir.path().join("app");
        let launch = old.relaunch_target(&sha, None, Some(&app)).unwrap();
        let (tell, told) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let (new, sha, two) = (&new, &sha, built("two"));
            scope.spawn(move || {
                new.publish(sha, &two, 1.0).unwrap();
                tell.send(()).unwrap();
            });
            assert!(told.recv_timeout(PLAY_POLL).is_err(), "it waits");
            assert_eq!(std::fs::read(&launch.game).unwrap(), b"one");
            launch.give_up();
            drop(launch);
            told.recv().unwrap();
        });
        assert_eq!(old.lookup(&sha), None);
        assert!(new.lookup(&sha).is_some());

        // A receipt that cannot be written leaves the last build usable.
        let three = built("three");
        std::fs::create_dir(three.with_extension("json")).unwrap();
        assert!(old.publish(&sha, &three, 1.0).is_err());
        assert!(new.lookup(&sha).is_some());
    }

    /// Not a test: a launch, and the native game it becomes.
    #[test]
    #[ignore = "a child process of another test"]
    fn native_game() {
        let Some(dir) = std::env::var_os(HOST_DIR).map(PathBuf::from) else {
            return;
        };
        let sha = "a".repeat(64);
        let cache = Cache::new(dir.join("cache"), REVISION);
        let booting = dir.join(std::process::id().to_string());
        let end = std::env::var("END").unwrap();
        if std::env::var_os(HOST_REPLACES_ITSELF).is_some() {
            if end == "unwritable marker" {
                let nothing = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                // SAFETY: setrlimit(2) only reads the struct. Ignored, the
                // signal leaves the write to fail.
                unsafe {
                    libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
                    assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &nothing), 0);
                }
            }
            let Some(launch) = cache.relaunch_target(&sha, None, Some(&dir)) else {
                return;
            };
            // The process that found the game becomes it.
            let error = Command::new(std::env::current_exe().unwrap())
                .args(std::env::args_os().skip(1))
                .env_remove(HOST_REPLACES_ITSELF)
                .exec();
            launch.give_up();
            panic!("cannot become the game: {error}");
        }
        if std::env::var_os(RESTARTED).is_some() {
            // Its settings restarted it, so nothing launched this process.
            let own = cache.executable(&sha);
            if matches!(cache.start(&sha, Some(&sha), Some(&own)), Start::Dynamic(_)) {
                return;
            }
        }
        let launch = match end.as_str() {
            _ if std::env::var_os(RESTARTED).is_some() => None,
            "unreadable ROM" => cache.launch(&dir.join("absent"), Some(&sha), None),
            _ => cache.relaunch_target(&sha, Some(&sha), None),
        };
        assert!(launch.is_none());
        std::fs::write(booting, "").unwrap();
        match end.as_str() {
            "abort" => std::process::abort(),
            // The harness turns it into an orderly exit, as `main` does.
            "panic" => panic!("EntryNotAdmitted"),
            "abort with a child" => {
                let child = Command::new("/bin/sleep").arg("5").spawn();
                child.expect("the game's child");
                std::process::abort();
            }
            "early" | "start" => {
                let survived = native_start::EARLY_PLAY - u32::from(end == "early");
                let mut early = native_start::EarlyPlay::default();
                for _ in 0..survived {
                    early.note_field();
                }
                std::process::abort();
            }
            "exit" | "unreadable ROM" | "unwritable marker" => std::process::exit(2),
            _ => std::thread::sleep(Duration::from_secs(600)),
        }
    }

    struct GameProcess(std::process::Child);

    impl GameProcess {
        /// Launch [`native_game`], to end as `end` says.
        fn new(bench: &Bench, end: &str) -> Self {
            Self::with(bench, end, HOST_REPLACES_ITSELF)
        }

        /// The same game after a restart from its own settings.
        fn again(bench: &Bench, end: &str) -> Self {
            Self::with(bench, end, RESTARTED)
        }

        fn with(bench: &Bench, end: &str, how: &str) -> Self {
            let mut game = Command::new(std::env::current_exe().unwrap());
            game.args(["--exact", "aot_manager::tests::native_game", "--ignored"])
                .env(HOST_DIR, bench.dir.path())
                .env(how, "1")
                .env("END", end)
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            Self(game.spawn().unwrap())
        }

        /// Returns whether it got as far as being the native game.
        fn booting(&mut self, bench: &Bench) -> bool {
            let file = bench.dir.path().join(self.0.id().to_string());
            let mut over = false;
            until("booting or over", || {
                over = self.0.try_wait().unwrap().is_some();
                over || file.exists()
            });
            file.exists()
        }

        fn signal(&mut self, name: &str) {
            let mut kill = Command::new("/bin/kill");
            kill.args([&format!("-{name}"), &self.0.id().to_string()]);
            assert!(kill.status().unwrap().success());
            until(name, || self.0.try_wait().unwrap().is_some());
        }
    }

    impl Drop for GameProcess {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// A bench with one native game, for [`native_game`].
    fn with_native_game() -> (Bench, Cache, String) {
        let bench = Bench::new("");
        let cache = bench.cache(REVISION);
        let sha = "a".repeat(64);
        cache.own(&cache.dir(&sha)).unwrap();
        publish_native_game(&bench, "game");
        (bench, cache, sha)
    }

    fn publish_native_game(bench: &Bench, text: &str) {
        let built = bench.dir.path().join("built");
        std::fs::write(&built, text).unwrap();
        let published = bench.cache(REVISION).publish(&"a".repeat(64), &built, 1.0);
        published.unwrap();
    }

    /// Launch the game and let it end. Returns whether it was the native one.
    fn play_until(bench: &Bench, end: &str) -> bool {
        let start = GameProcess::new(bench, end);
        see_out(bench, start, end)
    }

    fn see_out(bench: &Bench, mut start: GameProcess, end: &str) -> bool {
        let native = start.booting(bench);
        if native && end.chars().all(char::is_uppercase) {
            start.signal(end);
        }
        start.0.wait().unwrap();
        native
    }

    #[test]
    fn a_native_game_that_crashes_twice_in_early_play_is_not_chosen_again() {
        for crash in ["abort", "early", "panic", "KILL", "abort with a child"] {
            let (bench, cache, sha) = with_native_game();
            let play = |end| play_until(&bench, end);
            assert!(play(crash));
            assert!(!play("exit"), "{crash}: the dynamic engine, once");
            assert_eq!(cache.standing(&sha), Standing::Current, "{crash}");
            assert!(play(crash), "{crash}: once more");
            assert!(!play("exit"), "{crash}");
            assert!(matches!(cache.standing(&sha), Standing::Failed(_)));
            assert!(!play("exit"), "{crash}: for good");
            publish_native_game(&bench, "game");
            assert!(play(crash), "{crash}: until it is built again");
            publish_native_game(&bench, "game");
            assert!(play("exit"), "{crash}: which also forgets the first one");
        }
    }

    #[test]
    fn a_start_that_is_not_native_says_why() {
        let (bench, cache, sha) = with_native_game();
        let app = bench.dir.path().join("app");
        let why = || match cache.start(&sha, None, Some(&app)) {
            Start::Dynamic(why) => Some(why),
            Start::AsIs => panic!("this process has no code for it"),
            Start::Become(launch) => {
                launch.give_up();
                None
            }
        };
        assert_eq!(why(), None);
        assert!(play_until(&bench, "abort"));
        assert_eq!(why(), Some(NotNative::CrashedEarly));
        assert_eq!(why(), None, "it gets one more chance");
        assert!(play_until(&bench, "abort"));
        assert_eq!(why(), Some(NotNative::NoBuild), "it is ruled out");
        publish_native_game(&bench, "game");
        cache.decline(&sha, true).unwrap();
        assert_eq!(why(), Some(NotNative::Declined));
        let absent = cache.start(&"b".repeat(64), None, Some(&app));
        assert!(matches!(absent, Start::Dynamic(NotNative::NoBuild)));
        let lost = cache.start(&sha, None, None);
        assert!(matches!(lost, Start::Dynamic(NotNative::Unknown(_))));
    }

    #[test]
    fn only_crashes_with_no_good_start_in_between_add_up() {
        for end in ["start", "exit", "unreadable ROM", "INT", "TERM", "HUP"] {
            let (bench, cache, sha) = with_native_game();
            let play = |end| play_until(&bench, end);
            assert!(play(end));
            assert!(play(end), "{end} is not a crash");
            assert!(play("abort"));
            assert!(!play("exit"));
            assert!(play(end));
            assert!(play("abort"), "{end}");
            assert!(!play("exit"), "{end}");
            // Quitting in early play says nothing either way.
            let failed = cache.standing(&sha) != Standing::Current;
            assert_eq!(failed, end != "start", "{end}");
        }
    }

    #[test]
    fn a_native_game_that_restarts_itself_crashes_at_most_twice() {
        for crash in ["abort", "early", "panic", "KILL"] {
            let (bench, cache, sha) = with_native_game();
            let again = |end| see_out(&bench, GameProcess::again(&bench, end), end);
            assert!(again("start"), "{crash}: a good start leaves nothing");
            assert!(again("exit"), "{crash}");
            assert!(again(crash));
            assert!(!again("exit"), "{crash}: the dynamic engine, once");
            assert!(again(crash), "{crash}: once more");
            assert!(!again("exit"), "{crash}");
            assert!(matches!(cache.standing(&sha), Standing::Failed(_)));
            assert!(!again("exit"), "{crash}: for good");
        }
        // A crash after a restart and one after a launch are two as well.
        let (bench, cache, sha) = with_native_game();
        assert!(see_out(
            &bench,
            GameProcess::again(&bench, "abort"),
            "abort"
        ));
        assert!(!play_until(&bench, "exit"));
        assert!(play_until(&bench, "abort"));
        assert!(!play_until(&bench, "exit"));
        assert!(matches!(cache.standing(&sha), Standing::Failed(_)));

        // One that is still starting has not crashed.
        let (bench, ..) = with_native_game();
        let mut first = GameProcess::again(&bench, "wait");
        assert!(first.booting(&bench));
        assert!(see_out(&bench, GameProcess::again(&bench, "exit"), "exit"));
        first.signal("TERM");
        assert!(play_until(&bench, "exit"));
    }

    #[test]
    fn instant_play_stays_chosen_for_one_build_until_it_is_unchosen() {
        let (bench, cache, sha) = with_native_game();
        let again = |end| see_out(&bench, GameProcess::again(&bench, end), end);
        cache.decline(&sha, true).unwrap();
        assert_eq!(cache.standing(&sha), Standing::Declined);
        for _ in 0..2 {
            assert!(!again("exit"), "restarted");
            assert!(!play_until(&bench, "exit"), "launched");
        }
        cache.decline(&sha, false).unwrap();
        assert_eq!(cache.standing(&sha), Standing::Current);
        assert!(again("exit") && play_until(&bench, "exit"));

        cache.decline(&sha, true).unwrap();
        publish_native_game(&bench, "better");
        assert_eq!(cache.standing(&sha), Standing::Current, "another build");
        assert!(play_until(&bench, "exit"));
        assert!(cache.decline(&"b".repeat(64), true).is_err(), "no build");
    }

    #[test]
    fn an_offer_is_withdrawn_when_another_window_has_ruled_the_build_out() {
        let bench = Bench::new("");
        let rom = bench.rom("a", 1);
        let crashes = |number: usize| {
            for at in 0..number {
                let sha = rom_sha256(&rom).unwrap();
                let cache = bench.cache(REVISION);
                let build = cache.read_receipt(&sha).unwrap().executable_sha256;
                let marker = format!("starting-{build}-{at}");
                std::fs::write(cache.dir(&sha).join(marker), "").unwrap();
            }
        };
        type Change<'a> = &'a dyn Fn();
        let cases: [(&str, Change, &str, bool); 6] = [
            ("nothing", &|| (), "", true),
            ("one crash", &|| crashes(1), "Instant Play", true),
            ("two crashes", &|| crashes(2), "crashed twice", false),
            ("a failure", &|| bench.rule_out(&rom), "ruled out", false),
            (
                "another build",
                &|| {
                    let (cache, sha) = (bench.cache(REVISION), rom_sha256(&rom).unwrap());
                    let built = bench.dir.path().join("built");
                    std::fs::write(&built, "better").unwrap();
                    cache.stage(&built, cache.identity_for(&sha), 1.0).unwrap();
                    cache.commit(&sha, &built).unwrap();
                },
                "tested",
                false,
            ),
            (
                "no build",
                &|| std::fs::remove_dir_all(bench.dir.path().join("cache")).unwrap(),
                "not there",
                false,
            ),
        ];
        for (what, change, why, offered) in cases {
            let sha = bench.untried(&rom);
            let built = bench.dir.path().join("built");
            std::fs::copy(bench.dir.path().join("game.sh"), &built).unwrap();
            let cache = bench.cache(REVISION);
            cache.publish(&sha, &built, 1.0).unwrap();
            let windows = [(); 2].map(|()| {
                bench.profile().set_automatic(false).unwrap();
                let window = bench.sharing_with_a_game(|| {});
                window.shelve(shelf(&[(&rom, Source::Played)]));
                until("offered", || window.phase(&rom) == Some(Phase::Ready));
                window
            });
            change();
            let [clicked, opened] = &windows;
            match clicked.recheck(&rom) {
                Ok(()) => assert_eq!(why, "", "{what}"),
                Err(said) => assert!(!why.is_empty() && said.contains(why), "{what}: {said}"),
            }
            assert_eq!(clicked.phase(&rom) == Some(Phase::Ready), offered, "{what}");
            opened.recheck_soon(&rom);
            if !offered {
                until(what, || opened.phase(&rom) == clicked.phase(&rom));
            }
        }
    }

    #[test]
    fn looking_again_does_not_forget_what_this_window_failed_at() {
        let bench = Bench::new("exit 3");
        let rom = bench.rom("a", 1);
        let window = bench.manager();
        bench.touch("full");
        window.request([rom.clone()]);
        let failed = || matches!(window.phase(&rom), Some(Phase::Failed(_)));
        until("failed", failed);
        window.recheck_soon(&rom);
        assert!(window.recheck(&rom).is_err());
        assert!(failed(), "it would be built again unasked");
    }

    #[test]
    fn games_starting_side_by_side_answer_for_themselves() {
        let (bench, ..) = with_native_game();
        let mut first = GameProcess::new(&bench, "wait");
        assert!(first.booting(&bench));
        let mut second = GameProcess::new(&bench, "wait");
        assert!(second.booting(&bench), "the first has not crashed");
        first.signal("TERM");
        second.signal("KILL");
        assert!(!play_until(&bench, "exit"), "the second one has");

        // A build that is replaced while it starts crashes for itself alone.
        let mut old = GameProcess::new(&bench, "wait");
        assert!(old.booting(&bench));
        publish_native_game(&bench, "better");
        old.signal("KILL");
        assert!(play_until(&bench, "exit"));
    }

    #[test]
    fn two_games_that_crash_side_by_side_are_two_crashes() {
        let (bench, cache, sha) = with_native_game();
        let mut both = [(); 2].map(|()| GameProcess::new(&bench, "wait"));
        for start in &mut both {
            assert!(start.booting(&bench));
        }
        for start in &mut both {
            start.signal("KILL");
        }
        assert!(!play_until(&bench, "exit"));
        assert!(matches!(cache.standing(&sha), Standing::Failed(_)));
        assert!(!play_until(&bench, "exit"), "for good");
    }

    #[test]
    fn a_start_that_cannot_leave_its_marker_is_not_a_crash() {
        let (bench, ..) = with_native_game();
        assert!(!play_until(&bench, "unwritable marker"));
        assert!(play_until(&bench, "exit"));
    }

    /// Try the untried build of `rom` once, in a window of its own.
    fn try_once(bench: &Bench, rom: &Path) -> Phase {
        let manager = bench.automatic(REVISION);
        manager.shelve(shelf(&[(&rom.to_path_buf(), Source::Found)]));
        let mut phase = None;
        until("tried", || {
            phase = manager.phase(rom);
            phase.as_ref().is_some_and(Phase::is_ready) || matches!(phase, Some(Phase::Failed(_)))
        });
        phase.unwrap()
    }

    /// The two known games that crash as native builds, among others.
    #[test]
    fn only_a_build_that_plays_is_offered() {
        let says = |flat, compiled| {
            let progress = Progress {
                flat,
                compiled,
                ..PICTURE
            };
            format!("echo '{}'; exit", progress.line())
        };
        let (native_flat, flat) = (says(true, 1), says(true, 0));
        const CRASHED: &str = "compatibility fallback did not";
        for (plays, end) in [
            ("", Ok(false)),
            ("[ $NATIVE = yes ] && exit 101", Err((CRASHED, true))),
            ("[ $NATIVE = yes ] && kill -ABRT $$", Err((CRASHED, true))),
            // Nor does the dynamic engine get anywhere here.
            ("exit 101", Err(("far enough either", false))),
            ("exit 0", Err(("far enough either", false))),
            (
                "[ $NATIVE = yes ] && kill -KILL $$",
                Err(("the system", false)),
            ),
            (
                &format!("[ $NATIVE = yes ] && {{ {native_flat}; }}\n{flat}"),
                Ok(true),
            ),
            (
                &format!("[ $NATIVE = yes ] && {{ {native_flat}; }}"),
                Err(("no picture", false)),
            ),
            (
                // The comparison ran compiled code as well.
                &native_flat,
                Err(("could not be compared", false)),
            ),
            // The executable of another game, say.
            (&says(false, 0), Err(("compiled code", true))),
        ] {
            let bench = Bench::new("");
            bench.plays(&format!("echo x >> $B/tries\n{plays}"));
            let rom = bench.rom("a.z64", 1);
            let sha = bench.untried(&rom);
            let cache = bench.cache(REVISION);
            assert!(cache.launch(&rom, None, Some(bench.dir.path())).is_none());

            let phase = try_once(&bench, &rom);
            let offered = cache.launch(&rom, None, Some(bench.dir.path()));
            offered.iter().for_each(Launch::give_up);
            assert_eq!(offered.is_some(), end.is_ok(), "{plays}");
            let build = cache.intact(&sha).unwrap();
            let record = cache.trials(&sha, &build.executable_sha256);
            assert_eq!(record.attempts, 1);
            match (end, phase) {
                (Ok(flat), Phase::Ready) => {
                    let fields = aot_trial::FIELDS;
                    assert_eq!(record.passed, Some(Passed { fields, flat }));
                    let tries = bench.count("tries");
                    assert_eq!(try_once(&bench, &rom), Phase::Ready);
                    assert_eq!(bench.count("tries"), tries, "it is tried once");
                }
                (Err((why, refused)), Phase::Failed(reason)) => {
                    assert!(reason.contains(why), "{plays}: {reason}");
                    assert_eq!(record.passed, None);
                    assert_eq!(cache.failure(&sha).exists(), refused, "{plays}");
                }
                (_, phase) => panic!("{plays}: {phase:?}"),
            }
        }
    }

    #[test]
    fn a_trial_speaks_for_the_executable_it_tried_alone() {
        let bench = Bench::new("");
        let rom = bench.rom("a.z64", 1);
        let sha = bench.untried(&rom);
        let cache = bench.cache(REVISION);
        let executable = cache.intact(&sha).unwrap().executable_sha256;
        let passed = |executable_sha256: String| TrialRecord {
            schema: TRIAL_SCHEMA.to_owned(),
            executable_sha256,
            attempts: 1,
            passed: Some(Passed {
                fields: aot_trial::FIELDS,
                flat: false,
            }),
            refused: None,
        };
        cache.record_trial(&sha, &passed("0".repeat(64))).unwrap();
        assert!(cache.launch(&rom, None, Some(bench.dir.path())).is_none());
        assert_eq!(cache.trials(&sha, &executable).attempts, 0);

        cache.record_trial(&sha, &passed(executable)).unwrap();
        let launch = cache.launch(&rom, None, Some(bench.dir.path()));
        launch.expect("the build that passed is offered").give_up();
    }

    #[test]
    fn an_undecided_build_is_tried_three_times_and_then_only_on_request() {
        let bench = Bench::new("echo x >> $B/runs");
        bench.touch("impatient");
        bench.plays("echo $$ >> $B/started\nexec sleep 600");
        let rom = bench.rom("a.z64", 1);
        let sha = bench.untried(&rom);
        let cache = bench.cache(REVISION);
        for attempt in 1..=aot_trial::ATTEMPTS {
            assert!(!cache.failure(&sha).exists());
            let manager = bench.automatic(REVISION);
            let games = shelf(&[(&rom, Source::Played)]);
            manager.shelve(games.clone());
            until("given up", || match manager.phase(&rom) {
                Some(Phase::Failed(reason)) => {
                    assert!(reason.contains("did not go on after 0 fields"), "{reason}");
                    true
                }
                _ => false,
            });
            // The same window leaves it alone.
            manager.shelve(games);
            std::thread::sleep(2 * PLAY_POLL);
            assert!(matches!(manager.phase(&rom), Some(Phase::Failed(_))));
            let build = cache.intact(&sha).unwrap();
            let record = cache.trials(&sha, &build.executable_sha256);
            assert_eq!(record.attempts, attempt);
        }
        let Standing::Failed(reason) = cache.standing(&sha) else {
            panic!("it may be tried again");
        };
        assert!(reason.contains("did not go on after 0 fields"), "{reason}");
        assert!(matches!(try_once(&bench, &rom), Phase::Failed(_)));
        let build = cache.intact(&sha).unwrap();
        let record = cache.trials(&sha, &build.executable_sha256);
        assert_eq!(record.attempts, aot_trial::ATTEMPTS, "no more of them");
        if bench.count("started") > 0 {
            until("hung games gone", || all_gone(&bench.pids()));
        }

        // The player's request starts over, and builds nothing.
        std::fs::remove_file(bench.dir.path().join("impatient")).unwrap();
        bench.plays("");
        let manager = bench.manager();
        manager.request([rom.clone()]);
        until("ready", || manager.phase(&rom) == Some(Phase::Ready));
        assert_eq!(bench.count("runs"), 0);
    }

    #[test]
    fn a_trial_that_ends_fn64_three_times_is_not_started_a_fourth_time() {
        let bench = Bench::new("echo x >> $B/runs");
        bench.plays("echo $$ >> $B/started\n[ -e $B/go ] || exec sleep 600");
        let rom = bench.rom("a.z64", 1);
        let sha = bench.untried(&rom);
        let cache = bench.cache(REVISION);
        for attempt in 1..=aot_trial::ATTEMPTS {
            assert_eq!(cache.standing(&sha), Standing::Untried);
            let host = Host::start(&bench, false);
            until("started", || bench.count("started") == attempt as usize);
            drop(host);
            until("gone", || all_gone(&bench.pids()));
        }
        assert!(!cache.failure(&sha).exists(), "nobody was left to say so");
        bench.touch("go");
        let phase = try_once(&bench, &rom);
        assert!(matches!(phase, Phase::Failed(_)), "{phase:?}");
        assert_eq!(bench.count("started"), aot_trial::ATTEMPTS as usize);
        assert!(cache.launch(&rom, None, Some(bench.dir.path())).is_none());

        let manager = bench.manager();
        manager.request([rom.clone()]);
        until("ready", || manager.phase(&rom) == Some(Phase::Ready));
        assert_eq!(
            bench.count("runs"),
            0,
            "the player's request builds nothing"
        );
    }

    #[test]
    fn unfinished_work_from_last_time_is_not_another_chance() {
        let bench = Bench::new("echo x >> $B/runs");
        let rom = bench.rom("a.z64", 1);
        let sha = bench.untried(&rom);
        let cache = bench.cache(REVISION);
        let build = cache.read_receipt(&sha).unwrap().executable_sha256;
        let waiting = bench.beside_a_game(BesideGame::Hold);
        waiting.resume([rom.clone()]);
        assert_eq!(waiting.shutdown(), [rom.clone()], "and not lost either");

        let mut record = cache.trials(&sha, &build);
        record.attempts = aot_trial::ATTEMPTS;
        let failed_since = || cache.record_trial(&sha, &record).unwrap();
        failed_since();
        let manager = bench.manager();
        let over = |manager: &AotManager| {
            matches!(manager.phase(&rom), Some(Phase::Failed(_) | Phase::Ready))
        };
        let paths = ProfilePaths::resolve(Some(bench.dir.path()));
        crate::rom_shelf::save_unfinished_builds(&paths, &[rom.clone()]).unwrap();
        crate::rom_drop::resume_unfinished_builds(&manager, &paths);
        until("over", || over(&manager));
        let phase = manager.phase(&rom);
        assert!(matches!(phase, Some(Phase::Failed(_))), "{phase:?}");
        assert_eq!(cache.trials(&sha, &build).attempts, aot_trial::ATTEMPTS);
        manager.request([rom.clone()]);
        until("ready", || manager.phase(&rom) == Some(Phase::Ready));

        // Asked for while it waits to go on.
        failed_since();
        let manager = bench.manager();
        manager.set_play(Play::Match);
        manager.resume([rom.clone()]);
        manager.request([rom.clone()]);
        manager.set_play(Play::Nothing);
        until("over", || over(&manager));
        assert_eq!(manager.phase(&rom), Some(Phase::Ready));
        assert_eq!(bench.count("runs"), 0);
    }

    #[test]
    fn a_stored_build_is_offered_without_a_compiler() {
        let bench = Bench::new("");
        let [there, declined, none] =
            [("a", 1), ("b", 2), ("c", 3)].map(|(name, fill)| bench.rom(name, fill));
        for rom in [&there, &declined] {
            bench.untried(rom);
            assert_eq!(try_once(&bench, rom), Phase::Ready);
        }
        let sha = rom_sha256(&declined).unwrap();
        bench.cache(REVISION).decline(&sha, true).unwrap();
        let window = bench.without_a_compiler();
        let games = [&there, &declined, &none].map(|rom| (rom, Source::Played));
        window.shelve(shelf(&games));
        until("looked at", || window.shared.state().scans == 0);
        assert_eq!(window.phase(&there), Some(Phase::Ready));
        assert_eq!(window.phase(&declined), Some(Phase::Declined));
        assert_eq!(window.phase(&none), None, "it cannot be built");
        window.prefer(&there, EngineMode::InstantPlay).unwrap();
        window
            .prefer(&declined, EngineMode::LocalNativeAot)
            .unwrap();
        assert_eq!(window.phase(&there), Some(Phase::Declined));
        window.recheck(&declined).unwrap();
    }

    /// Interleaving: another window's launch holds the publish lock, records
    /// the second crash and forgets the markers. A look in between finds the
    /// build in order and no crash.
    #[test]
    fn looking_again_waits_for_a_launch_that_is_deciding() {
        let bench = Bench::new("");
        let rom = bench.rom("a", 1);
        let sha = bench.untried(&rom);
        assert_eq!(try_once(&bench, &rom), Phase::Ready);
        let cache = bench.cache(REVISION);
        let window = bench.manager();
        let deciding = cache.lock_file(&sha, PUBLISH_LOCK).unwrap();
        deciding.lock().unwrap();
        let (answer, answered) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| answer.send(window.recheck(&rom)).unwrap());
            let early = answered.recv_timeout(Duration::from_millis(300));
            bench.rule_out(&rom);
            drop(deciding);
            assert!(early.is_err(), "it did not wait: {early:?}");
            let refusal = answered.recv().unwrap().unwrap_err();
            assert!(refusal.contains("ruled out"), "{refusal}");
        });
    }

    #[test]
    fn a_build_ruled_out_by_two_forced_quits_is_native_again_if_the_player_asks() {
        let bench = Bench::new("echo x >> $B/runs");
        let rom = bench.rom("a.z64", 1);
        let sha = bench.untried(&rom);
        let cache = bench.cache(REVISION);
        assert_eq!(try_once(&bench, &rom), Phase::Ready);
        let build = cache.read_receipt(&sha).unwrap().executable_sha256;
        for quit in 0..2 {
            let marker = format!("starting-{build}-{quit}");
            std::fs::write(cache.dir(&sha).join(marker), "").unwrap();
        }
        let launch = || cache.launch(&rom, None, Some(bench.dir.path()));
        assert!(launch().is_none());
        assert!(matches!(cache.standing(&sha), Standing::Failed(_)));

        let manager = bench.manager();
        manager.request([rom.clone()]);
        until("ready", || manager.phase(&rom) == Some(Phase::Ready));
        assert_eq!(bench.count("runs"), 0, "it is there, so it is not built");
        launch().expect("native again").give_up();
    }

    /// The limit is on silence, so no speed is too slow.
    #[test]
    fn a_slow_trial_gets_new_time_with_every_report() {
        let bench = Bench::new("");
        bench.plays(
            "for n in 10 20 30; do while [ ! -e $B/$n ]; do sleep 0.01; done\n\
             echo \"{\\\"schema\\\":\\\"fn64.trial-start.v1\\\",\\\"fields\\\":$n,\\\"flat\\\":true,\\\"compiled\\\":1}\"; done",
        );
        let rom = bench.rom("a.z64", 1);
        bench.untried(&rom);
        let manager = bench.automatic(REVISION);
        manager.shelve(shelf(&[(&rom, Source::Played)]));
        let until_when = || {
            let mut state = manager.shared.state();
            let running = state.live(&EffectiveRomSource::BaseRom(rom.clone()))?;
            running.patience.as_ref().map(|patience| patience.until)
        };
        until("started", || until_when().is_some());
        for report in ["10", "20", "30"] {
            let before = until_when();
            bench.touch(report);
            // The last report is followed by the end.
            until("new time", || until_when() != before);
        }
        until("ready", || manager.phase(&rom) == Some(Phase::Ready));
    }

    #[test]
    fn a_trial_gives_way_to_a_game_and_starts_over_afterwards() {
        for asked in [false, true] {
            let bench = Bench::new("");
            bench.plays("echo $$ >> $B/started\nwhile [ ! -e $B/go ]; do sleep 0.01; done");
            let rom = bench.rom("a.z64", 1);
            let sha = bench.untried(&rom);
            let playing = bench.lease();
            let manager = bench.automatic(REVISION);
            if asked {
                manager.request([rom.clone()]);
            } else {
                manager.shelve(shelf(&[(&rom, Source::Played)]));
            }
            until("waits", || manager.phase(&rom) == Some(Phase::TrialQueued));
            std::thread::sleep(2 * PLAY_POLL);
            assert_eq!(bench.count("started"), 0);
            drop(playing);
            until("started", || bench.count("started") == 1);
            assert_eq!(manager.phase(&rom), Some(Phase::Trying));

            let playing = bench.lease();
            until("gone", || all_gone(&bench.pids()));
            until("put back", || {
                manager.phase(&rom) == Some(Phase::TrialQueued)
            });
            bench.touch("go");
            std::thread::sleep(2 * PLAY_POLL);
            assert_eq!(bench.count("started"), 1);
            let cache = bench.cache(REVISION);
            let build = cache.intact(&sha).unwrap();
            let record = cache.trials(&sha, &build.executable_sha256);
            assert_eq!(record.attempts, 0, "that says nothing about the game");
            drop(playing);
            until("ready", || manager.phase(&rom) == Some(Phase::Ready));
        }
    }

    #[test]
    fn a_trial_ends_with_its_window_and_the_next_one_repeats_it() {
        for killed in [false, true] {
            let bench = Bench::new("");
            bench.plays("echo $$ >> $B/started\n[ -e $B/go ] || exec sleep 600");
            let rom = bench.rom("a.z64", 1);
            let sha = bench.untried(&rom);
            let cache = bench.cache(REVISION);
            if killed {
                let host = Host::start(&bench, false);
                until("started", || bench.count("started") == 1);
                drop(host);
            } else {
                let manager = bench.automatic(REVISION);
                manager.shelve(shelf(&[(&rom, Source::Played)]));
                until("started", || bench.count("started") == 1);
                assert_eq!(manager.shutdown(), Vec::<PathBuf>::new(), "not asked for");
            }
            until("gone", || all_gone(&bench.pids()));
            assert_eq!(cache.standing(&sha), Standing::Untried);
            let build = cache.intact(&sha).unwrap();
            let record = cache.trials(&sha, &build.executable_sha256);
            // Nobody was left to take it back.
            assert_eq!(record.attempts, u32::from(killed));
            bench.touch("go");
            assert_eq!(try_once(&bench, &rom), Phase::Ready);
        }
    }

    #[test]
    fn a_trial_sees_nothing_of_the_player_and_leaves_nothing_behind() {
        let bench = Bench::new("");
        bench.plays("touch $TMPDIR/rescued; pwd > $B/cwd; env > $B/env; for a; do echo \"$a\" >> $B/args; done");
        let rom = bench.rom("a.z64", 1);
        let sha = bench.untried(&rom);
        let mut host = Host::command(&bench);
        host.env("FN64_FRAME_DUMP", bench.dir.path())
            .env("ROM", &rom);
        let host = Host(host.spawn().unwrap());
        let cache = bench.cache(REVISION);
        until("passed", || cache.standing(&sha) == Standing::Current);
        drop(host);

        let read = |name| std::fs::read_to_string(bench.dir.path().join(name)).unwrap();
        let args = read("args");
        let args: Vec<_> = args.lines().collect();
        let after = |option| {
            let at = args.iter().position(|arg| *arg == option).unwrap();
            PathBuf::from(args[at + 1])
        };
        for option in ["--trial-start", "--no-audio"] {
            assert!(args.contains(&option), "{args:?}");
        }
        let profile = after("--profile-dir");
        assert_eq!(profile.parent(), Some(cache.dir(&sha).as_path()));
        assert_eq!(after("--rom").parent(), Some(profile.as_path()));
        assert!(!profile.exists(), "removed again");
        let cwd = PathBuf::from(read("cwd").trim());
        assert_eq!(cwd.file_name(), profile.file_name());
        let env = read("env");
        let leaked = |line: &&str| line.starts_with("FN64_") || line.starts_with("ROM=");
        assert_eq!(env.lines().find(leaked), None);
        let mut temporary = env.lines().filter_map(|line| line.strip_prefix("TMPDIR="));
        let temporary = Path::new(temporary.next().unwrap());
        assert_eq!(temporary.parent(), Some(profile.as_path()));
        assert!(!cache.dir(&sha).join("trial.log").exists());
    }

    #[test]
    fn a_switched_off_trial_waits_for_the_switch_or_the_player() {
        for asked in [false, true] {
            let bench = Bench::new("");
            bench.plays("echo $$ >> $B/started\n[ -e $B/go ] || exec sleep 600");
            let rom = bench.rom("a.z64", 1);
            bench.untried(&rom);
            let manager = bench.automatic(REVISION);
            manager.shelve(shelf(&[(&rom, Source::Played)]));
            until("started", || bench.count("started") == 1);
            manager.set_automatic(false).unwrap();
            until("gone", || all_gone(&bench.pids()));
            std::thread::sleep(2 * PLAY_POLL);
            assert_eq!(manager.phase(&rom), Some(Phase::Untried));
            assert_eq!(bench.count("started"), 1);
            bench.touch("go");
            if asked {
                manager.request([rom.clone()]);
            } else {
                manager.set_automatic(true).unwrap();
            }
            until("ready", || manager.phase(&rom) == Some(Phase::Ready));
        }
    }

    #[test]
    fn worker_count_respects_concurrency_and_core_threshold() {
        assert_eq!(
            [1, 4, 7, 8, 12, 16, 64].map(|c| worker_count(c, BuildConcurrency::Auto)),
            [1, 1, 1, 2, 2, 2, 2]
        );
        assert_eq!(
            [1, 8, 16].map(|c| worker_count(c, BuildConcurrency::One)),
            [1, 1, 1]
        );
        assert_eq!(
            [1, 4, 16].map(|c| worker_count(c, BuildConcurrency::Two)),
            [2, 2, 2]
        );
    }

    /// Opus R1 B1 probe 1: a refused plan build must never erase an active
    /// build's early-crash verdict (`crashed.json`) and revive it.
    #[test]
    fn r1_probe_failed_plan_build_must_not_revive_a_build_that_crashed_twice() {
        let bench = Bench::new(
            r#"echo x >> $B/runs
[ -n "$AS_OBSERVED_STORE" ] && exit 3
exit 4"#,
        );
        let rom = bench.rom("a.z64", 1);
        let sha = bench.untried(&rom);
        let cache = bench.cache(REVISION);
        assert_eq!(try_once(&bench, &rom), Phase::Ready);
        let v0 = cache.read_receipt(&sha).unwrap();
        // What `hold_for_launch` records on the second early crash.
        cache
            .record_active_crash(&sha, &v0, native_start::CRASHED_TWICE)
            .unwrap();
        assert!(matches!(cache.standing(&sha), Standing::Failed(_)));
        assert!(matches!(bench.start(&rom), Start::Dynamic(_)));

        // The player goes on dynamically and leaves a plan at clean exit.
        write_test_observed_plan(&cache.observed_dir(&sha), &sha, 0x8020_0000, &"1".repeat(64));
        assert!(matches!(bench.start(&rom), Start::Dynamic(_)));
        bench.automatic(REVISION).finish(rom.clone());
        assert_eq!(bench.count("runs"), 1);
        assert!(matches!(cache.standing(&sha), Standing::Failed(_)));
        assert!(
            matches!(bench.start(&rom), Start::Dynamic(_)),
            "REVIVED: the build that crashed twice must never be launched again"
        );
    }

    /// Opus R1 B1 probe 2: a crash verdict and a refused plan build must live
    /// in separate files so neither erases the other and no rebuild loop forms.
    #[test]
    fn r1_probe_crash_verdict_and_plan_verdict_stay_isolated() {
        let bench = Bench::new("echo x >> $B/runs\nexit 3");
        let rom = bench.rom("a.z64", 1);
        let sha = bench.untried(&rom);
        let cache = bench.cache(REVISION);
        assert_eq!(try_once(&bench, &rom), Phase::Ready);
        let v0 = cache.read_receipt(&sha).unwrap();
        write_test_observed_plan(&cache.observed_dir(&sha), &sha, 0x8020_0000, &"1".repeat(64));
        for round in 0..3 {
            bench.automatic(REVISION).finish(rom.clone());
            if round == 0 {
                // Before v0 crashes, v0 stays active after Plan 1's refusal.
                assert_eq!(cache.standing(&sha), Standing::Current);
                // Two early crashes of the active build via real `hold_for_launch` path.
                cache
                    .record_active_crash(&sha, &v0, native_start::CRASHED_TWICE)
                    .unwrap();
            } else {
                // Once v0 crashed and Plan 1 failed, neither revives the other.
                assert!(matches!(cache.standing(&sha), Standing::Failed(_)));
                assert!(matches!(bench.start(&rom), Start::Dynamic(_)));
            }
        }
        assert_eq!(
            bench.count("runs"),
            1,
            "plan 1 was refused once and must remain final across crash verdicts"
        );
    }

    /// Opus R1 S1 probe: a finished `Untried` build of the same engine waiting
    /// for its trial must be trialed (not discarded and recompiled from
    /// scratch) when a session exits and flushes `observed/plan.json`.
    #[test]
    fn r1_probe_plan_flushed_at_exit_preserves_finished_untried_build() {
        for plan in [false, true] {
            let bench = Bench::new(
                r#"echo x >> $B/runs
DIGEST=$(sed -n 's/.*"plan_sha256"[[:space:]]*:[[:space:]]*"\([0-9a-f]\{64\}\)".*/\1/p' "$AS_OBSERVED_STORE/plan.json" | head -n 1)
game "plan"
echo "{\"schema\":\"fn64.aot-probe.build.v1\",\"status\":\"built\",\"rom_sha256\":\"$SHA\",\"timing_revision\":\"$AS_CLOCK\",\"fn64_sha\":\"0123abcd\",\"dirty\":\"false\",\"profile\":\"$AS_PROFILE\",\"overlay_policy\":\"$AS_OVERLAYS\",\"build_secs\":1.0,\"observed_plan_digest\":\"$DIGEST\"}""#,
            );
            let rom = bench.rom("a.z64", 1);
            let sha = bench.untried(&rom);
            let cache = bench.cache(REVISION);
            assert_eq!(cache.standing(&sha), Standing::Untried);
            if plan {
                write_test_observed_plan(
                    &cache.observed_dir(&sha),
                    &sha,
                    0x8020_0000,
                    &"1".repeat(64),
                );
                assert_eq!(
                    cache.standing(&sha),
                    Standing::Untried,
                    "a newer observed plan must not discard an Untried build of this engine"
                );
            }
            bench.automatic(REVISION).finish(rom.clone());
            assert_eq!(
                bench.count("runs"),
                0,
                "plan={plan}: the finished build must be tried, not rebuilt"
            );
            let Start::Become(launch) = bench.start(&rom) else {
                panic!("plan={plan}: the tried build must be immediately launchable natively");
            };
            launch.give_up();
            if plan {
                assert_eq!(
                    cache.standing(&sha),
                    Standing::RefreshObserved,
                    "after trial passes, the newer plan remains queued for background refresh"
                );
            } else {
                assert_eq!(cache.standing(&sha), Standing::Current);
            }
        }
    }

    fn r2_refused_v0(bench: &Bench, rom: &Path) -> (Cache, String) {
        let sha = bench.untried(rom);
        // The native run reports no compiled code: a definite refusal.
        bench.plays("echo x >> $B/tries\nNATIVE=no");
        assert!(matches!(try_once(bench, rom), Phase::Failed(_)));
        let cache = bench.cache(REVISION);
        assert!(matches!(cache.standing(&sha), Standing::Failed(_)));
        write_test_observed_plan(&cache.observed_dir(&sha), &sha, 0x8020_0000, &"1".repeat(64));
        (cache, sha)
    }

    /// Opus R2-1 probe 1: one refused trial and one refused plan must each be final.
    #[test]
    fn r2_probe_refused_trial_and_refused_plan_are_each_final() {
        let bench = Bench::new("echo x >> $B/runs\nexit 3");
        let rom = bench.rom("a.z64", 1);
        let (cache, sha) = r2_refused_v0(&bench, &rom);
        let first = bench.count("tries");
        for _ in 0..4 {
            bench.automatic(REVISION).finish(rom.clone());
            assert!(matches!(cache.standing(&sha), Standing::Failed(_)));
        }
        assert_eq!((bench.count("runs"), bench.count("tries")), (1, first));
    }

    /// Opus R2-1 probe 2: a build refused by its trial must not become launchable
    /// because a later observed-plan build failed and overwrote `failed.json`.
    #[test]
    fn r2_probe_refused_trial_is_not_revived_by_a_refused_plan() {
        let bench = Bench::new("echo x >> $B/runs\nrm -f $B/plays\nexit 3");
        let rom = bench.rom("a.z64", 1);
        let (cache, sha) = r2_refused_v0(&bench, &rom);
        bench.automatic(REVISION).finish(rom.clone());
        assert!(matches!(cache.standing(&sha), Standing::Failed(_)));
        let start = bench.start(&rom);
        let native = matches!(start, Start::Become(_));
        if let Start::Become(launch) = start {
            launch.give_up();
        }
        assert!(!native, "REVIVED: a build its trial refused is launched");
    }

    /// Opus R2 B1 verification through the real `hold_for_launch` crash-marker path.
    #[test]
    fn r2_probe_two_real_early_crashes_survive_a_refused_plan() {
        let bench = Bench::new("echo x >> $B/runs\nexit 3");
        let rom = bench.rom("a.z64", 1);
        let sha = bench.untried(&rom);
        let cache = bench.cache(REVISION);
        assert_eq!(try_once(&bench, &rom), Phase::Ready);
        for _ in 0..8 {
            match bench.start(&rom) {
                Start::Become(launch) => {
                    drop(launch); // its marker stays, held by nobody: a crash
                }
                Start::Dynamic(_) => {}
                Start::AsIs => panic!("as is"),
            }
        }
        assert!(matches!(cache.standing(&sha), Standing::Failed(_)));
        write_test_observed_plan(&cache.observed_dir(&sha), &sha, 0x8020_0000, &"1".repeat(64));
        for _ in 0..3 {
            bench.automatic(REVISION).finish(rom.clone());
            assert!(matches!(bench.start(&rom), Start::Dynamic(_)));
        }
        assert_eq!(bench.count("runs"), 1);
    }

    #[test]
    fn cold_aot_build_accepts_clean_cold_native_and_rejects_play_observed_or_untried() {
        let bench = Bench::new("echo x >> $B/runs");
        let rom = bench.rom("cold.z64", 7);
        let sha = bench.untried(&rom);
        let cache = bench.cache(REVISION);

        // Untried build is not eligible for online rooms.
        assert_eq!(cache.cold_aot_build(&sha), None);

        // After passing its trial, a clean cold build (no PlayObserved) is eligible.
        assert_eq!(try_once(&bench, &rom), Phase::Ready);
        let cold = cache
            .cold_aot_build(&sha)
            .expect("trial-passed cold build must be eligible");
        assert_eq!(cold.executable, cache.executable(&sha));

        // Declining native excludes it from room negotiation.
        cache.decline(&sha, true).unwrap();
        assert_eq!(cache.cold_aot_build(&sha), None);
        cache.decline(&sha, false).unwrap();
        assert_eq!(cache.cold_aot_build(&sha), Some(cold.clone()));

        // A build whose receipt carries a machine-local PlayObserved plan digest
        // must be rejected so peers never disagree on ProgramArtifactIdentity.
        let mut receipt = cache.read_receipt(&sha).unwrap();
        receipt.identity.observed_plan_digest = ObservedPlanDigest(Some("a".repeat(64)));
        std::fs::write(
            cache.receipt(&sha),
            serde_json::to_vec_pretty(&receipt).unwrap(),
        )
        .unwrap();
        assert_eq!(cache.cold_aot_build(&sha), None);
    }

    fn encode_test_vcdiff_varint(mut v: u64, out: &mut Vec<u8>) {
        let mut buf = [0u8; 10];
        let mut n = 0usize;
        buf[n] = (v & 0x7f) as u8;
        n += 1;
        v >>= 7;
        while v > 0 {
            buf[n] = ((v & 0x7f) as u8) | 0x80;
            n += 1;
            v >>= 7;
        }
        while n > 0 {
            n -= 1;
            out.push(buf[n]);
        }
    }

    fn build_test_vcdiff_suffix(source: &[u8], suffix: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let prefix_len = source.len() - suffix.len();
        let mut target = source[..prefix_len].to_vec();
        target.extend_from_slice(suffix);
        let mut inst = Vec::new();
        inst.push(19); // COPY size=0 mode=SELF
        encode_test_vcdiff_varint(prefix_len as u64, &mut inst);
        inst.push(1); // ADD size=0
        encode_test_vcdiff_varint(suffix.len() as u64, &mut inst);
        let addr = [0u8];
        let mut delta = Vec::new();
        encode_test_vcdiff_varint(target.len() as u64, &mut delta);
        delta.push(0);
        encode_test_vcdiff_varint(suffix.len() as u64, &mut delta);
        encode_test_vcdiff_varint(inst.len() as u64, &mut delta);
        encode_test_vcdiff_varint(addr.len() as u64, &mut delta);
        delta.extend_from_slice(suffix);
        delta.extend_from_slice(&inst);
        delta.extend_from_slice(&addr);
        let mut out = vec![0xd6, 0xc3, 0xc4, 0x00, 0x00, 0x01];
        encode_test_vcdiff_varint(source.len() as u64, &mut out);
        encode_test_vcdiff_varint(0, &mut out);
        encode_test_vcdiff_varint(delta.len() as u64, &mut out);
        out.extend_from_slice(&delta);
        (out, target)
    }

    fn build_test_ips(offset: usize, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::from(&b"PATCH"[..]);
        out.push((offset >> 16) as u8);
        out.push((offset >> 8) as u8);
        out.push(offset as u8);
        out.extend_from_slice(&(data.len() as u16).to_be_bytes());
        out.extend_from_slice(data);
        out.extend_from_slice(b"EOF");
        out
    }

    fn synthetic_elf_z64(seed: u8) -> Vec<u8> {
        let mut rom = vec![seed; 0x4000];
        rom[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        rom[0x20..0x34].fill(b' ');
        rom[0x20..0x29].copy_from_slice(b"SYNTHROM ");
        rom[0x3e] = b'E';
        let elf = &mut rom[0x1900..];
        elf[0..6].copy_from_slice(&[0x7f, b'E', b'L', b'F', 1, 2]);
        elf[0x10..0x14].copy_from_slice(&[0, 2, 0, 8]);
        let entry: u32 = 0x8000_0400;
        elf[0x18..0x1c].copy_from_slice(&entry.to_be_bytes());
        elf[0x1c..0x20].copy_from_slice(&0x34u32.to_be_bytes());
        elf[0x2a..0x2c].copy_from_slice(&0x20u16.to_be_bytes());
        elf[0x2c..0x2e].copy_from_slice(&1u16.to_be_bytes());
        let words: [u32; 4] = [0x3c08_8000, 0x2508_0001, 0x1000_ffff, 0];
        let code: Vec<u8> = words.iter().flat_map(|w| w.to_be_bytes()).collect();
        let file_at = 0x400u32;
        let len = code.len() as u32;
        elf[0x34..0x38].copy_from_slice(&1u32.to_be_bytes());
        elf[0x38..0x3c].copy_from_slice(&file_at.to_be_bytes());
        elf[0x3c..0x40].copy_from_slice(&entry.to_be_bytes());
        elf[0x40..0x44].copy_from_slice(&0u32.to_be_bytes());
        elf[0x44..0x48].copy_from_slice(&len.to_be_bytes());
        elf[0x48..0x4c].copy_from_slice(&len.to_be_bytes());
        elf[0x4c..0x50].copy_from_slice(&5u32.to_be_bytes());
        elf[file_at as usize..file_at as usize + code.len()].copy_from_slice(&code);
        rom
    }

    #[test]
    fn soft_patch_compiles_caches_under_effective_sha_isolates_base_and_invalidates_on_change() {
        let bench = Bench::new(&format!("game native\n{BUILT}"));
        let base_z64 = synthetic_elf_z64(0x11);
        let base_sha = hex_digest(&base_z64);
        // Write base ROM byte-swapped (.v64) to prove base ROM immutability on disk.
        let mut base_v64 = base_z64.clone();
        for pair in base_v64.as_chunks_mut::<2>().0 {
            pair.swap(0, 1);
        }
        let rom_path = bench.dir.path().join("base.v64");
        std::fs::write(&rom_path, &base_v64).unwrap();

        let patch_v1 = build_test_ips(0x20, b"MODV1   ");
        let patch_v2 = build_test_ips(0x20, b"MODV2   ");
        let patch_path = bench.dir.path().join("mod.ips");
        std::fs::write(&patch_path, &patch_v1).unwrap();

        let paths = ProfilePaths::resolve(Some(bench.dir.path()));
        let target = EffectiveRomSource::SoftPatch {
            rom: rom_path.clone(),
            patch: patch_path.clone(),
        };
        let id_v1 = effective_rom_identity(&paths, &target).expect("resolve v1");
        assert_eq!(id_v1.source_sha256, base_sha);
        assert_ne!(id_v1.effective_sha256, base_sha);

        // Compile base ROM and soft-patched v1 via AotManager.
        let manager = bench.without_a_game();
        manager.launch(rom_path.clone(), false);
        manager.launch_target(target.clone(), false);
        until("base ready", || manager.phase(&rom_path) == Some(Phase::Ready));
        until("v1 ready", || {
            manager.phase_target(&target) == Some(Phase::Ready)
        });

        let cache = bench.cache(REVISION);
        // Cache directories are strictly isolated (`aot-cache/<B>/` vs `aot-cache/<D1>/`).
        assert!(cache.executable(&base_sha).is_file());
        assert!(cache.executable(&id_v1.effective_sha256).is_file());
        let base_receipt = cache.read_receipt(&base_sha).unwrap();
        assert_eq!(base_receipt.provenance, None);
        let v1_receipt = cache.read_receipt(&id_v1.effective_sha256).unwrap();
        assert!(matches!(
            v1_receipt.provenance,
            Some(NativeBuildProvenance::SoftPatch {
                ref source_sha256,
                ref derived_sha256,
                ..
            }) if source_sha256 == &base_sha && derived_sha256 == &id_v1.effective_sha256
        ));
        // Soft-patched builds never enter online room negotiation.
        assert_eq!(cache.cold_aot_build(&id_v1.effective_sha256), None);
        assert!(cache.cold_aot_build(&base_sha).is_some());

        // Starting with base binary installed must switch to D1, never run B.
        let exe = std::env::current_exe().unwrap();
        let chosen = cache.start(&id_v1.effective_sha256, Some(&base_sha), Some(&exe));
        match chosen {
            Start::Become(launch) => {
                assert_eq!(launch.game, cache.executable(&id_v1.effective_sha256));
                launch.give_up();
            }
            _ => panic!("expected Start::Become for D1"),
        }

        // Mutating patch bytes (`v1 -> v2`) changes effective SHA (`D1 -> D2`),
        // invalidating D1 cleanly and building a fresh isolated cache entry.
        std::fs::write(&patch_path, &patch_v2).unwrap();
        let id_v2 = effective_rom_identity(&paths, &target).expect("resolve v2");
        assert_ne!(id_v2.effective_sha256, id_v1.effective_sha256);
        assert_ne!(id_v2.effective_sha256, base_sha);
        assert!(matches!(
            cache.start(
                &id_v2.effective_sha256,
                Some(&id_v1.effective_sha256),
                Some(&exe),
            ),
            Start::Dynamic(NotNative::NoBuild)
        ));

        let manager2 = bench.without_a_game();
        manager2.launch_target(target.clone(), false);
        until("v2 ready", || {
            manager2.phase_target(&target) == Some(Phase::Ready)
        });
        assert!(cache.executable(&id_v2.effective_sha256).is_file());
        // Base ROM file on disk is 100% untouched throughout.
        assert_eq!(std::fs::read(&rom_path).unwrap(), base_v64);
    }

    #[test]
    fn mod_profile_vcdiff_compiles_under_effective_sha_requires_approval_and_invalidates() {
        let bench = Bench::new(&format!("game native\n{BUILT}"));
        let base_z64 = synthetic_elf_z64(0x22);
        let base_sha = hex_digest(&base_z64);
        let rom_path = bench.dir.path().join("source.z64");
        std::fs::write(&rom_path, &base_z64).unwrap();

        let (vcdiff_v1, derived_v1) = build_test_vcdiff_suffix(&base_z64, &[0xaa; 16]);
        let patch_sha_v1 = hex_digest(&vcdiff_v1);
        let derived_sha_v1 = hex_digest(&derived_v1);
        assert_ne!(derived_sha_v1, base_sha);

        let profile_dir = bench.dir.path().join("mod-vcdiff");
        std::fs::create_dir_all(profile_dir.join("patches")).unwrap();
        let patch_file = profile_dir.join("patches/step1.vcdiff");
        std::fs::write(&patch_file, &vcdiff_v1).unwrap();
        let profile_path = profile_dir.join("profile.toml");
        let write_profile = |patch_sha: &str, out_sha: &str| {
            let toml = format!(
                r#"schema = "fn64.mod-profile.v1"
id = "synthetic-vcdiff-aot"
source_sha256 = "{base_sha}"
output_sha256 = "{out_sha}"

[[packages]]
id = "core"
version = "1.0.0"
dependencies = []
permissions = ["image.patch"]
settings = []
memory_rules = []

[[packages.patches]]
path = "patches/step1.vcdiff"
sha256 = "{patch_sha}"
format = "vcdiff"
input_sha256 = "{base_sha}"
output_sha256 = "{out_sha}"
"#
            );
            std::fs::write(&profile_path, toml).unwrap();
        };
        write_profile(&patch_sha_v1, &derived_sha_v1);

        let paths = ProfilePaths::resolve(Some(bench.dir.path()));
        let target = EffectiveRomSource::ModProfile {
            rom: rom_path.clone(),
            profile: profile_path.clone(),
            approved_receipt: None,
            render_backend: crate::cli::RenderBackendKind::Reference,
        };

        // Unapproved mod profile is refused before compiling or caching.
        assert!(effective_rom_identity(&paths, &target).is_err());

        // Approve receipt R1 and compile via AotManager.
        let resolved = crate::mod_profile::resolve_mod_profile(
            &rom_path,
            &profile_path,
            &paths,
            crate::cli::RenderBackendKind::Reference,
            None,
        )
        .expect("resolve vcdiff profile");
        let receipt_v1 = resolved.receipt_sha256.to_hex();
        crate::mod_profile::record_receipt_approval(
            &paths,
            resolved.receipt_sha256,
            &resolved.canonical_receipt_bytes,
        )
        .expect("approve R1");

        let pinned_target = EffectiveRomSource::ModProfile {
            rom: rom_path.clone(),
            profile: profile_path.clone(),
            approved_receipt: Some(receipt_v1.clone()),
            render_backend: crate::cli::RenderBackendKind::Reference,
        };
        let id = effective_rom_identity(&paths, &pinned_target).expect("approved profile resolves");
        assert_eq!(id.effective_sha256, derived_sha_v1);
        assert_eq!(id.approved_mod_receipt.as_deref(), Some(receipt_v1.as_str()));

        let manager = bench.without_a_game();
        manager.launch_target(pinned_target.clone(), false);
        until("vcdiff profile ready", || {
            manager.phase_target(&pinned_target) == Some(Phase::Ready)
        });

        let cache = bench.cache(REVISION);
        assert!(cache.executable(&derived_sha_v1).is_file());
        assert!(!cache.executable(&base_sha).exists());
        let receipt = cache.read_receipt(&derived_sha_v1).unwrap();
        assert!(matches!(
            receipt.provenance,
            Some(NativeBuildProvenance::ModProfile {
                ref source_sha256,
                ref derived_sha256,
                ref receipt_sha256,
                ref patch_steps_sha256,
                ..
            }) if source_sha256 == &base_sha
                && derived_sha256 == &derived_sha_v1
                && receipt_sha256 == &receipt_v1
                && patch_steps_sha256 == &[patch_sha_v1.clone()]
        ));
        // Offline mod-profile builds never enter online room negotiation.
        assert_eq!(cache.cold_aot_build(&derived_sha_v1), None);

        // Changing the VCDIFF patch invalidates both the receipt pin and the cached effective SHA.
        let (vcdiff_v2, derived_v2) = build_test_vcdiff_suffix(&base_z64, &[0xbb; 16]);
        let patch_sha_v2 = hex_digest(&vcdiff_v2);
        let derived_sha_v2 = hex_digest(&derived_v2);
        std::fs::write(&patch_file, &vcdiff_v2).unwrap();
        write_profile(&patch_sha_v2, &derived_sha_v2);
        assert!(effective_rom_identity(&paths, &pinned_target).is_err());
        assert!(matches!(
            cache.start(&derived_sha_v2, Some(&derived_sha_v1), Some(&std::env::current_exe().unwrap())),
            Start::Dynamic(NotNative::NoBuild)
        ));
        // Base ROM untouched on disk.
        assert_eq!(std::fs::read(&rom_path).unwrap(), base_z64);
    }

    #[test]
    fn settings_only_mod_profile_refuses_native_aot_and_never_touches_base_cache() {
        let bench = Bench::new(&format!("game native\n{BUILT}"));
        let base_z64 = synthetic_elf_z64(0x33);
        let base_sha = hex_digest(&base_z64);
        let rom_path = bench.dir.path().join("base.z64");
        std::fs::write(&rom_path, &base_z64).unwrap();

        // Pre-populate a ready native build in `aot-cache/<B>/` for the unpatched base ROM.
        let manager = bench.without_a_game();
        manager.launch(rom_path.clone(), false);
        until("base ready", || manager.phase(&rom_path) == Some(Phase::Ready));
        let cache = bench.cache(REVISION);
        let base_dir = cache.dir(&base_sha);
        let snapshot_entries = || -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(&base_dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        let before_entries = snapshot_entries();
        let before_receipt = std::fs::read(cache.receipt(&base_sha)).unwrap();

        // Create and approve a settings-only mod profile (`source_sha256 == output_sha256`).
        let profile_dir = bench.dir.path().join("settings-only");
        std::fs::create_dir_all(&profile_dir).unwrap();
        let profile_path = profile_dir.join("profile.toml");
        let toml = format!(
            r#"schema = "fn64.mod-profile.v1"
id = "synthetic-settings-only"
source_sha256 = "{base_sha}"
output_sha256 = "{base_sha}"

[[packages]]
id = "sim-settings"
version = "1.0.0"
dependencies = []
permissions = ["settings.simulation"]
patches = []
memory_rules = []

[[packages.settings]]
key = "controller-pak"
kind = "bool"
value = false
"#
        );
        std::fs::write(&profile_path, toml).unwrap();

        let paths = ProfilePaths::resolve(Some(bench.dir.path()));
        let resolved = crate::mod_profile::resolve_mod_profile(
            &rom_path,
            &profile_path,
            &paths,
            crate::cli::RenderBackendKind::Reference,
            None,
        )
        .expect("resolve settings-only profile");
        assert!(resolved.native_aot_ineligible_reason().is_some());
        let receipt_hex = resolved.receipt_sha256.to_hex();
        crate::mod_profile::record_receipt_approval(
            &paths,
            resolved.receipt_sha256,
            &resolved.canonical_receipt_bytes,
        )
        .expect("approve settings-only profile");

        let target = EffectiveRomSource::ModProfile {
            rom: rom_path.clone(),
            profile: profile_path.clone(),
            approved_receipt: Some(receipt_hex),
            render_backend: crate::cli::RenderBackendKind::Reference,
        };
        // Refused by `effective_rom_identity` and `RomImage::read_target`.
        let err = effective_rom_identity(&paths, &target).unwrap_err();
        assert!(err.contains("settings-only"), "{err}");

        // Launching via AotManager fails without touching `aot-cache/<B>/` or
        // writing any staging/starting/crashed markers.
        let manager2 = bench.without_a_game();
        manager2.launch_target(target.clone(), false);
        until("settings-only refused", || {
            matches!(manager2.phase_target(&target), Some(Phase::Failed(_)))
        });
        assert_eq!(snapshot_entries(), before_entries);
        assert_eq!(std::fs::read(cache.receipt(&base_sha)).unwrap(), before_receipt);
        assert!(cache.cold_aot_build(&base_sha).is_some());
    }

    #[test]
    fn mod_profile_with_memory_rules_refuses_native_aot_and_never_touches_cache() {
        let bench = Bench::new(&format!("game native\n{BUILT}"));
        let base_z64 = synthetic_elf_z64(0x44);
        let base_sha = hex_digest(&base_z64);
        let rom_path = bench.dir.path().join("base.z64");
        std::fs::write(&rom_path, &base_z64).unwrap();

        let (vcdiff, derived) = build_test_vcdiff_suffix(&base_z64, &[0xcc; 16]);
        let patch_sha = hex_digest(&vcdiff);
        let derived_sha = hex_digest(&derived);
        assert_ne!(base_sha, derived_sha);

        let profile_dir = bench.dir.path().join("with-rules");
        std::fs::create_dir_all(profile_dir.join("patches")).unwrap();
        std::fs::create_dir_all(profile_dir.join("rules")).unwrap();
        std::fs::write(profile_dir.join("patches/step1.vcdiff"), &vcdiff).unwrap();
        let rules_bytes = b"81300010 1234\n";
        let rules_sha = hex_digest(rules_bytes);
        std::fs::write(profile_dir.join("rules/data.gs"), rules_bytes).unwrap();
        let profile_path = profile_dir.join("profile.toml");
        let toml = format!(
            r#"schema = "fn64.mod-profile.v1"
id = "synthetic-rules-aot-gate"
source_sha256 = "{base_sha}"
output_sha256 = "{derived_sha}"

[[packages]]
id = "core"
version = "1.0.0"
dependencies = []
permissions = ["image.patch", "memory.read", "memory.write"]
settings = []

[[packages.patches]]
path = "patches/step1.vcdiff"
sha256 = "{patch_sha}"
format = "vcdiff"
input_sha256 = "{base_sha}"
output_sha256 = "{derived_sha}"

[[packages.memory_rules]]
path = "rules/data.gs"
sha256 = "{rules_sha}"
format = "gameshark"
target_sha256 = "{derived_sha}"
"#
        );
        std::fs::write(&profile_path, toml).unwrap();

        let paths = ProfilePaths::resolve(Some(bench.dir.path()));
        let resolved = crate::mod_profile::resolve_mod_profile(
            &rom_path,
            &profile_path,
            &paths,
            crate::cli::RenderBackendKind::Reference,
            None,
        )
        .expect("resolve profile with rules");
        assert!(resolved.native_aot_ineligible_reason().is_some());
        let receipt_hex = resolved.receipt_sha256.to_hex();
        crate::mod_profile::record_receipt_approval(
            &paths,
            resolved.receipt_sha256,
            &resolved.canonical_receipt_bytes,
        )
        .expect("approve profile with rules");

        let target = EffectiveRomSource::ModProfile {
            rom: rom_path,
            profile: profile_path,
            approved_receipt: Some(receipt_hex),
            render_backend: crate::cli::RenderBackendKind::Reference,
        };
        let err = effective_rom_identity(&paths, &target).unwrap_err();
        assert!(err.contains("memory rules"), "{err}");
        let cache = bench.cache(REVISION);
        assert!(!cache.dir(&derived_sha).exists());
        assert!(!cache.dir(&base_sha).exists());
    }

    #[test]
    fn receipt_phase_timings_default_for_legacy_json_and_roundtrip_when_present() {
        let legacy_json = r#"{
            "schema": "fn64.native-game.v1",
            "timing_revision": "block",
            "engine_revision": "0123abcd",
            "profile": "play-native",
            "overlays": "native",
            "executable_sha256": "deadbeef",
            "build_secs": 12.5
        }"#;
        let legacy: Receipt = serde_json::from_str(legacy_json).expect("legacy receipt");
        assert!(legacy.phase_timings.is_none());
        assert_eq!(legacy.build_secs, 12.5);

        let with_timings = Receipt {
            phase_timings: Some(BuildPhaseTimings {
                discover_secs: Some(1.25),
                compile_secs: Some(11.25),
                total_secs: Some(12.5),
            }),
            ..legacy
        };
        let encoded = serde_json::to_string(&with_timings).expect("serialize receipt");
        let decoded: Receipt = serde_json::from_str(&encoded).expect("roundtrip receipt");
        assert_eq!(
            decoded.phase_timings,
            Some(BuildPhaseTimings {
                discover_secs: Some(1.25),
                compile_secs: Some(11.25),
                total_secs: Some(12.5),
            })
        );
    }

    #[test]
    fn background_build_caps_recompile_jobs_during_solo_play() {
        let script = format!(
            "echo \"$FN64_RECOMPILE_JOBS\" > \"$B/jobs.txt\"\n\
             echo '{{\"schema\":\"fn64.aot-probe.stage.v1\",\"stage\":\"compiling\"}}'\n\
             game native\n\
             {BUILT}",
        );
        let bench = Bench::new(&script);
        let rom = bench.rom("alpha.z64", 1);
        let sha = rom_sha256(&rom).unwrap();
        let manager = bench.beside_a_game(BesideGame::Background);
        manager.request([rom.clone()]);
        until("background build finished", || {
            matches!(
                manager.phase(&rom),
                Some(Phase::Untried | Phase::TrialQueued)
            )
        });
        manager.shutdown();

        let recorded: usize = bench
            .lines("jobs.txt")
            .first()
            .expect("jobs line")
            .trim()
            .parse()
            .expect("jobs count");
        let cores = std::thread::available_parallelism().map_or(4, usize::from);
        let expected_cap = (cores / 2).clamp(1, 2);
        assert_eq!(
            recorded, expected_cap,
            "background build during Play::Solo must cap FN64_RECOMPILE_JOBS"
        );
        let receipt = bench
            .cache(REVISION)
            .read_receipt(&sha)
            .expect("persisted receipt");
        let timings = receipt
            .phase_timings
            .expect("phase_timings persisted on new build receipt");
        assert!(timings.discover_secs.is_some());
        assert!(timings.compile_secs.is_some());
        assert!(timings.total_secs.is_some());
    }

    #[test]
    fn early_pass_trial_passes_after_healthy_streak_and_records_actual_fields() {
        let bench = Bench::new("");
        bench.plays(
            "for n in 10 20 30 40; do\n\
             echo \"{\\\"schema\\\":\\\"fn64.trial-start.v1\\\",\\\"fields\\\":$n,\\\"flat\\\":false,\\\"compiled\\\":100}\"\n\
             done\n\
             exit 0",
        );
        let rom = bench.rom("fast.z64", 11);
        let sha = bench.untried(&rom);
        let cache = bench.cache(REVISION);
        assert_eq!(try_once(&bench, &rom), Phase::Ready);
        let build = cache.intact(&sha).unwrap();
        let record = cache.trials(&sha, &build.executable_sha256);
        assert_eq!(
            record.passed,
            Some(Passed {
                fields: 40,
                flat: false,
            })
        );
        cache
            .launch(&rom, None, Some(bench.dir.path()))
            .expect("early-passed native build is offered")
            .give_up();
    }

    #[test]
    fn slow_booting_trial_flat_for_200_fields_then_healthy_still_passes() {
        let bench = Bench::new("");
        bench.plays(
            "for n in 10 50 100 150 190; do\n\
             echo \"{\\\"schema\\\":\\\"fn64.trial-start.v1\\\",\\\"fields\\\":$n,\\\"flat\\\":true,\\\"compiled\\\":50}\"\n\
             done\n\
             for n in 200 210 220 230; do\n\
             echo \"{\\\"schema\\\":\\\"fn64.trial-start.v1\\\",\\\"fields\\\":$n,\\\"flat\\\":false,\\\"compiled\\\":500}\"\n\
             done\n\
             exit 0",
        );
        let rom = bench.rom("slow_boot.z64", 12);
        let sha = bench.untried(&rom);
        let cache = bench.cache(REVISION);
        assert_eq!(try_once(&bench, &rom), Phase::Ready);
        let build = cache.intact(&sha).unwrap();
        let record = cache.trials(&sha, &build.executable_sha256);
        assert_eq!(
            record.passed,
            Some(Passed {
                fields: 230,
                flat: false,
            })
        );
    }

    #[test]
    fn premature_exit_before_early_pass_streak_is_still_rejected_as_crash() {
        let bench = Bench::new("");
        bench.plays(
            "if [ $NATIVE = yes ]; then\n\
             echo '{\"schema\":\"fn64.trial-start.v1\",\"fields\":10,\"flat\":false,\"compiled\":100}'\n\
             echo '{\"schema\":\"fn64.trial-start.v1\",\"fields\":20,\"flat\":false,\"compiled\":200}'\n\
             exit 0\n\
             fi\n\
             echo '{\"schema\":\"fn64.trial-start.v1\",\"fields\":600,\"flat\":false,\"compiled\":0}'\n\
             exit 0",
        );
        let rom = bench.rom("premature.z64", 13);
        let sha = bench.untried(&rom);
        let cache = bench.cache(REVISION);
        let phase = try_once(&bench, &rom);
        assert!(
            matches!(phase, Phase::Failed(ref reason) if reason.contains("crashed after 20 fields")),
            "expected crash refusal, got {phase:?}"
        );
        assert!(cache.launch(&rom, None, Some(bench.dir.path())).is_none());
        assert!(cache.failure(&sha).exists());
    }

    #[test]
    fn prewarm_builds_in_background_respects_automatic_and_is_cancelable() {
        let bench = Bench::new(&format!(
            "echo $$ >> $B/started\nwhile [ ! -e $B/go ]; do sleep 0.01; done\ngame native\n{BUILT}"
        ));
        let rom = bench.rom("prewarm.z64", 14);

        // With automatic builds disabled, prewarm is a no-op.
        let manual = bench.manager();
        manual.prewarm(rom.clone());
        std::thread::sleep(2 * PLAY_POLL);
        assert_eq!(bench.count("started"), 0);
        drop(manual);

        // Re-enable automatic builds; prewarm starts and can be cancelled cleanly.
        bench.profile().set_automatic(true).unwrap();
        let auto = bench.automatic(REVISION);
        auto.prewarm(rom.clone());
        until("prewarm started", || bench.count("started") == 1);
        auto.cancel_prewarm(&rom);
        until("prewarm cancelled", || all_gone(&bench.pids()));
        assert_eq!(auto.phase(&rom), Some(Phase::InstantReady));

        // Cancelling prewarm must never cancel an explicit foreground launch.
        auto.launch(rom.clone(), false);
        until("launch started", || bench.count("started") == 2);
        auto.cancel_prewarm(&rom);
        bench.touch("go");
        until("launch ready", || auto.phase(&rom) == Some(Phase::Ready));
    }

    #[test]
    fn removing_folder_atomically_cancels_automatic_builds_without_requeuing_and_keeps_foreground() {
        let bench = Bench::new(&format!(
            "echo $$ >> $B/started\nwhile [ ! -e $B/go ]; do sleep 0.01; done\ngame native\n{BUILT}"
        ));
        let folder_rom = bench.rom("folder_auto.z64", 16);
        let launched_rom = bench.rom("foreground_launch.z64", 17);

        bench.profile().set_automatic(true).unwrap();
        let manager = bench.automatic(REVISION);
        // Shelve folder_rom as an added folder ROM; wait for its automatic build to start.
        manager.shelve(vec![Shelved {
            path: folder_rom.clone(),
            source: Source::Added,
        }]);
        until("folder automatic build started", || bench.count("started") == 1);

        // Remove the folder atomically: cancels the running automatic build and
        // updates the shelf before `advance()`/`replan()`, so it must NOT requeue.
        manager.cancel_prewarm_and_shelve([folder_rom.clone()], Vec::new());
        until("folder build killed", || all_gone(&bench.pids()));
        std::thread::sleep(3 * PLAY_POLL);
        assert_eq!(
            bench.count("started"),
            1,
            "removed folder ROM must not immediately requeue after cancel"
        );
        assert_eq!(manager.phase(&folder_rom), Some(Phase::InstantReady));

        // Active foreground `Reason::Launch` must survive folder removal even if
        // its ROM path was in the removed folder list.
        manager.shelve(vec![Shelved {
            path: launched_rom.clone(),
            source: Source::Added,
        }]);
        manager.launch(launched_rom.clone(), false);
        until("foreground launch started", || bench.count("started") == 2);
        manager.cancel_prewarm_and_shelve([launched_rom.clone()], Vec::new());
        bench.touch("go");
        until("foreground launch finished", || {
            manager.phase(&launched_rom) == Some(Phase::Ready)
        });
    }

    #[test]
    fn bulk_prewarm_bounds_scan_workers_and_deduplicates_unknown_roms() {
        let bench = Bench::new(&format!("game native\n{BUILT}"));
        let roms: Vec<PathBuf> = (0..32u8)
            .map(|i| bench.rom(&format!("bulk_{i:02}.z64"), 40 + i))
            .collect();

        bench.profile().set_automatic(true).unwrap();
        let manager = bench.automatic(REVISION);
        // Hold builds with Play::Match so we isolate scan worker concurrency and
        // deduplication cleanly without spinning up 32 compiler subprocesses.
        manager.set_play(Play::Match);

        // Submit each ROM twice across a single batch and a repeated batch.
        let mut doubled = Vec::with_capacity(roms.len() * 2);
        for rom in &roms {
            doubled.push(rom.clone());
            doubled.push(rom.clone());
        }
        manager.prewarm_batch(doubled);
        manager.prewarm_batch(roms.clone());

        until("all bulk prewarm scans settled", || {
            let state = manager.shared.state();
            state.prewarm_scan_workers == 0 && state.prewarm_scan_queue.is_empty()
        });
        let peak = manager
            .shared
            .prewarm_scan_peak
            .load(std::sync::atomic::Ordering::SeqCst);
        let total = manager
            .shared
            .prewarm_scan_total
            .load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            peak >= 1 && peak <= MAX_PREWARM_SCAN_WORKERS,
            "prewarm scan worker concurrency exceeded bound: peak={peak}, max={MAX_PREWARM_SCAN_WORKERS}"
        );
        assert_eq!(
            total,
            roms.len(),
            "duplicate bulk prewarm entries must be scanned at most once (total={total}, unique={})",
            roms.len()
        );
        // Every unique ROM has a resolved standing queued for prewarm once match ends.
        let state = manager.shared.state();
        for rom in &roms {
            assert!(
                state
                    .standings
                    .contains_key(&EffectiveRomSource::BaseRom(rom.clone())),
                "missing standing for {}",
                rom.display()
            );
        }
    }

    /// Forces the exact interleaving where an overlapping `prewarm` /
    /// `prewarm_batch` and a folder removal (`cancel_prewarm_and_shelve`) both
    /// arrive while a pre-warm scan worker is actively hashing `rom` off-lock.
    #[test]
    fn overlapping_prewarm_during_in_flight_scan_deduplicates_and_honors_cancel() {
        use std::sync::Barrier;

        let bench = Bench::new(&format!(
            "echo $$ >> $B/started\ngame native\n{BUILT}"
        ));
        let rom = bench.rom("in_flight_dedup.z64", 77);

        bench.profile().set_automatic(true).unwrap();
        let manager = bench.automatic(REVISION);

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let hook_entered = Arc::clone(&entered);
        let hook_release = Arc::clone(&release);
        let hook_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hook_calls_clone = Arc::clone(&hook_calls);
        *manager
            .shared
            .prewarm_scan_hook
            .lock()
            .expect("hook lock") = Some(Arc::new(move |_| {
            if hook_calls_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                hook_entered.wait();
                hook_release.wait();
            }
        }));

        // Start first scan and pause it deterministically while hashing off-lock.
        manager.prewarm(rom.clone());
        entered.wait();

        // Overlapping prewarm calls for the in-flight target must deduplicate.
        manager.prewarm(rom.clone());
        manager.prewarm_batch([rom.clone(), rom.clone()]);
        {
            let state = manager.shared.state();
            let key = EffectiveRomSource::BaseRom(rom.clone());
            assert!(state.prewarm_scan_in_flight.contains_key(&key));
            assert!(
                state.prewarm_scan_queue.is_empty(),
                "overlapping prewarm must not requeue an in-flight scan target"
            );
            assert!(!state.prewarm_scan_queued.contains(&key));
        }

        // Remove the folder while the single scan is still paused at the barrier.
        manager.cancel_prewarm_and_shelve([rom.clone()], Vec::new());

        // Release the worker and wait for all scan activity to settle.
        release.wait();
        until("in-flight prewarm scan settled", || {
            let state = manager.shared.state();
            state.prewarm_scan_workers == 0 && state.prewarm_scan_in_flight.is_empty()
        });
        std::thread::sleep(2 * PLAY_POLL);

        assert_eq!(
            manager
                .shared
                .prewarm_scan_total
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "overlapping prewarm must never run a second scan"
        );
        assert_eq!(
            hook_calls.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(
            bench.count("started"),
            0,
            "cancelled in-flight scan must not enqueue or start a build"
        );
        assert_eq!(manager.phase(&rom), Some(Phase::InstantReady));
    }

    /// Interleaving: a trial is cancelled or shut down right before process
    /// launch (`uninterrupted` returns `Stop::Interrupted`). Repeated
    /// interruptions must never leak persisted `attempts` onto disk or push a
    /// healthy build to `Standing::Failed`.
    #[test]
    fn interrupted_trial_before_launch_does_not_leak_attempts() {
        let bench = Bench::new("");
        let rom = bench.rom("interrupted_trial.z64", 15);
        let sha = bench.untried(&rom);
        let cache = bench.cache(REVISION);
        let build = cache.intact(&sha).unwrap();
        let manager = bench.automatic(REVISION);
        let engine = manager
            .shared
            .engine
            .read()
            .unwrap()
            .clone()
            .expect("bench engine");
        let engine = &engine;
        let target = EffectiveRomSource::BaseRom(rom.clone());
        let image = RomImage::read(&rom).unwrap();

        // With `target` not live (cancelled before launch), every `try_out`
        // call hits `Stop::Interrupted` before spawning a child.
        for _ in 0..=aot_trial::ATTEMPTS {
            let res = manager.shared.try_out(engine, &target, &image, false);
            assert!(
                matches!(res, Err(Stop::Interrupted)),
                "expected Stop::Interrupted, got {res:?}"
            );
            assert_eq!(
                cache.trials(&sha, &build.executable_sha256).attempts,
                0,
                "interrupted trial must not persist an attempt"
            );
            assert_eq!(cache.standing(&sha), Standing::Untried);
        }
        assert!(!cache.trial_file(&sha).exists());
        assert_eq!(try_once(&bench, &rom), Phase::Ready);
    }

    #[test]
    fn build_queue_reorder_move_to_top_up_down_controls_exact_execution_order() {
        let bench = Bench::new(&format!(
            "echo \"$SHA\" >> $B/order\n\
             {WAIT}\
             game native\n{BUILT}"
        ));
        let roms: Vec<PathBuf> = (0..4u8)
            .map(|i| bench.rom(&format!("q{i}.z64"), 80 + i))
            .collect();
        bench.profile().set_build_concurrency(BuildConcurrency::One).unwrap();
        let manager = bench.manager();
        assert_eq!(manager.effective_concurrency(), 1);

        manager.request(roms.clone());
        until("first build started", || bench.count("started") == 2);

        let snap = manager.build_queue_snapshot();
        assert_eq!(snap.active.len(), 1);
        assert_eq!(snap.active[0].path, roms[0]);
        assert_eq!(
            snap.waiting.iter().map(|w| w.path.clone()).collect::<Vec<_>>(),
            vec![roms[1].clone(), roms[2].clone(), roms[3].clone()]
        );

        // Move q3 to top -> [q3, q1, q2]
        assert!(manager.move_rom_to_top(&roms[3]));
        assert!(!manager.move_rom_to_top(&roms[3]), "already at top");
        assert!(!manager.move_rom_up(&roms[3]), "already at top");
        assert_eq!(
            manager
                .build_queue_snapshot()
                .waiting
                .iter()
                .map(|w| w.path.clone())
                .collect::<Vec<_>>(),
            vec![roms[3].clone(), roms[1].clone(), roms[2].clone()]
        );

        // Move q3 down -> [q1, q3, q2]
        assert!(manager.move_rom_down(&roms[3]));
        assert_eq!(
            manager
                .build_queue_snapshot()
                .waiting
                .iter()
                .map(|w| w.path.clone())
                .collect::<Vec<_>>(),
            vec![roms[1].clone(), roms[3].clone(), roms[2].clone()]
        );

        // Move q2 up -> [q1, q2, q3]
        assert!(manager.move_rom_up(&roms[2]));
        assert!(!manager.move_rom_down(&roms[3]), "already at bottom");
        assert_eq!(
            manager
                .build_queue_snapshot()
                .waiting
                .iter()
                .map(|w| w.path.clone())
                .collect::<Vec<_>>(),
            vec![roms[1].clone(), roms[2].clone(), roms[3].clone()]
        );

        // Final user order: move q2 to top -> [q2, q1, q3]
        assert!(manager.move_rom_to_top(&roms[2]));
        let snap = manager.build_queue_snapshot();
        assert_eq!(
            snap.waiting
                .iter()
                .map(|w| (w.position, w.path.clone()))
                .collect::<Vec<_>>(),
            vec![
                (1, roms[2].clone()),
                (2, roms[1].clone()),
                (3, roms[3].clone()),
            ]
        );

        // Release all builds; with 1 slot they run strictly in top-down order.
        bench.touch("go");
        until("all reordered builds ready", || {
            roms.iter().all(|rom| manager.phase(rom) == Some(Phase::Ready))
        });

        let order = std::fs::read_to_string(bench.dir.path().join("order")).unwrap();
        let ran: Vec<&str> = order.lines().collect();
        let expected_shas: Vec<String> = [&roms[0], &roms[2], &roms[1], &roms[3]]
            .iter()
            .map(|rom| rom_sha256(rom).unwrap())
            .collect();
        assert_eq!(
            ran,
            expected_shas.iter().map(String::as_str).collect::<Vec<_>>(),
            "builds must execute in exact reordered top-down order"
        );
    }

    #[test]
    fn build_queue_reorder_starts_next_item_strictly_at_head_of_waiting() {
        let bench = Bench::new(&format!("{WAIT}game native\n{BUILT}"));
        let roms: Vec<PathBuf> = (0..4u8)
            .map(|i| bench.rom(&format!("ord_{i}.z64"), 90 + i))
            .collect();
        bench.profile().set_build_concurrency(BuildConcurrency::One).unwrap();
        let manager = bench.manager();
        // Hold execution in Play::Match while queuing and reordering so nothing starts yet.
        manager.set_play(Play::Match);
        manager.request(roms.clone());

        assert!(manager.move_rom_to_top(&roms[3]));
        // [roms[3], roms[0], roms[1], roms[2]] -> move roms[2] up twice -> [roms[3], roms[2], roms[0], roms[1]]
        assert!(manager.move_rom_up(&roms[2]));
        assert!(manager.move_rom_up(&roms[2]));
        // Expected waiting order: [roms[3], roms[2], roms[0], roms[1]]
        assert_eq!(
            manager
                .build_queue_snapshot()
                .waiting
                .iter()
                .map(|w| w.path.clone())
                .collect::<Vec<_>>(),
            vec![
                roms[3].clone(),
                roms[2].clone(),
                roms[0].clone(),
                roms[1].clone(),
            ]
        );

        // Leave match: slot 1 MUST start roms[3] first!
        manager.set_play(Play::Nothing);
        until("roms[3] started first", || {
            manager.phase(&roms[3]) == Some(Phase::Discovering)
        });
        assert_eq!(manager.phase(&roms[2]), Some(Phase::Queued));
        assert_eq!(manager.phase(&roms[0]), Some(Phase::Queued));
        assert_eq!(manager.phase(&roms[1]), Some(Phase::Queued));

        // Stop roms[3]: slot 1 MUST advance strictly to roms[2] next!
        manager.stop(&roms[3]);
        until("roms[2] started second", || {
            manager.phase(&roms[2]) == Some(Phase::Discovering)
        });
        assert_eq!(manager.phase(&roms[0]), Some(Phase::Queued));
        assert_eq!(manager.phase(&roms[1]), Some(Phase::Queued));
    }

    #[test]
    fn cancel_all_clears_waiting_and_non_launch_active_without_requeue_and_spares_launch() {
        let bench = Bench::new(&format!("{WAIT}game native\n{BUILT}"));
        let roms: Vec<PathBuf> = (0..4u8)
            .map(|i| bench.rom(&format!("cancel_all_{i}.z64"), 100 + i))
            .collect();
        bench.profile().set_automatic(true).unwrap();
        bench.profile().set_build_concurrency(BuildConcurrency::Two).unwrap();
        let manager = bench.automatic(REVISION);
        let games: Vec<_> = roms.iter().map(|rom| (rom, Source::Added)).collect();
        manager.shelve(shelf(&games));

        until("two background builds started", || bench.count("started") == 4);
        until("two builds queued", || {
            let snap = manager.build_queue_snapshot();
            snap.active.len() == 2 && snap.waiting.len() == 2
        });

        let cancelled = manager.cancel_all();
        assert_eq!(cancelled, 4);
        until("all background builds dead", || all_gone(&bench.pids()));
        std::thread::sleep(2 * PLAY_POLL);

        let snap = manager.build_queue_snapshot();
        assert!(snap.active.is_empty(), "active builds must be cancelled");
        assert!(snap.waiting.is_empty(), "waiting queue must stay empty");
        assert_eq!(bench.count("started"), 4, "cancel_all must not requeue");
        for rom in &roms {
            assert_eq!(manager.phase(rom), Some(Phase::InstantReady));
        }

        // Foreground Reason::Launch must survive cancel_all while waiting batch jobs clear.
        let fg = bench.rom("fg_launch.z64", 109);
        manager.request(roms[..2].to_vec());
        manager.launch(fg.clone(), false);
        until("foreground launch active", || {
            manager.phase(&fg) == Some(Phase::Discovering)
        });
        let bg_cancelled = manager.cancel_all();
        assert_eq!(bg_cancelled, 2);
        let snap = manager.build_queue_snapshot();
        assert_eq!(snap.active.len(), 1);
        assert_eq!(snap.active[0].path, fg);
        assert!(snap.waiting.is_empty());

        bench.touch("go");
        until("foreground launch completed", || {
            manager.phase(&fg) == Some(Phase::Ready)
        });
    }

    #[test]
    fn bounded_concurrency_core_budget_splitting_and_launch_preemption() {
        let bench = Bench::new(&format!(
            "echo \"$SHA:$FN64_RECOMPILE_JOBS\" >> $B/jobs.log\n\
             {WAIT}\
             game native\n{BUILT}"
        ));
        let rom_a = bench.rom("budget_a.z64", 110);
        let rom_b = bench.rom("budget_b.z64", 111);
        let rom_c = bench.rom("budget_c.z64", 112);
        let rom_fg = bench.rom("budget_fg.z64", 113);

        // 12 logical cores -> Auto resolves to 2 slots, default_shard_compile_jobs(12) == 10,
        // so 2 concurrent builds split to 5 jobs each!
        let make_with_cores = |cores: usize| {
            let root = bench.dir.path();
            let engine_dir = bench.engine_dir();
            let engine = Engine {
                discover_bin: engine_dir.join(BUILDER),
                shell_jsonl: engine_dir.join(HOST_RECORDS),
                rlib_dir: engine_dir.join("target").join("release").join("deps"),
                dir: engine_dir,
                toolchain_bin: PathBuf::from("/usr/bin"),
                free_space_floor: 1,
                free_space: |_| Ok(1),
                trial_patience: Duration::from_secs(3600),
                _in_use_lock: None,
            };
            AotManager::with_engine_paths_and_cores(
                bench.cache(REVISION),
                ProfilePaths::resolve(Some(root)),
                Ok(engine),
                bench.profile(),
                BesideGame::Hold,
                Play::Nothing,
                cores,
                || {},
            )
        };

        let low_core = make_with_cores(4);
        assert_eq!(low_core.concurrency(), BuildConcurrency::Auto);
        assert_eq!(low_core.effective_concurrency(), 1, "Auto < 8 cores -> 1 slot");
        low_core.set_concurrency(BuildConcurrency::Two).unwrap();
        assert_eq!(low_core.concurrency(), BuildConcurrency::Two);
        assert_eq!(low_core.effective_concurrency(), 2, "Explicit 2 -> 2 slots");
        low_core.set_concurrency(BuildConcurrency::Auto).unwrap();
        assert_eq!(low_core.concurrency(), BuildConcurrency::Auto);
        drop(low_core);

        let manager = make_with_cores(12);
        assert_eq!(manager.effective_concurrency(), 2, "Auto >= 8 cores -> 2 slots");
        let idle_snap = manager.build_queue_snapshot();
        assert_eq!(idle_snap.total_core_budget, 10);

        manager.request([rom_a.clone(), rom_b.clone(), rom_c.clone()]);
        until("2 concurrent builds started", || bench.count("started") == 4);
        let snap = manager.build_queue_snapshot();
        assert_eq!(snap.active.len(), 2);
        assert_eq!(snap.waiting.len(), 1);
        assert_eq!(snap.per_slot_core_budget, 5);
        assert!(snap.active.iter().all(|item| item.compiler_jobs == 5));

        // Foreground Reason::Launch preempts BOTH background slots and gets full 12 cores!
        manager.launch(rom_fg.clone(), false);
        until("foreground launch preempted batch builds", || {
            bench.count("started") == 6 && manager.phase(&rom_fg) == Some(Phase::Discovering)
        });
        let fg_snap = manager.build_queue_snapshot();
        assert_eq!(fg_snap.active.len(), 1);
        assert_eq!(fg_snap.active[0].path, rom_fg);
        assert_eq!(fg_snap.active[0].compiler_jobs, 12);
        assert_eq!(fg_snap.waiting.len(), 3);

        // Verify recorded FN64_RECOMPILE_JOBS for batch (5) and foreground launch (12).
        let fg_sha = rom_sha256(&rom_fg).unwrap();
        let jobs_log = std::fs::read_to_string(bench.dir.path().join("jobs.log")).unwrap();
        let entries: Vec<(&str, usize)> = jobs_log
            .lines()
            .filter_map(|line| {
                let (sha, jobs) = line.split_once(':')?;
                Some((sha, jobs.parse::<usize>().ok()?))
            })
            .collect();
        assert!(
            entries.iter().any(|(sha, jobs)| *sha != fg_sha && *jobs == 5),
            "expected 2-slot batch build to get 5 jobs on 12 cores: {entries:?}"
        );
        assert!(
            entries.iter().any(|(sha, jobs)| *sha == fg_sha && *jobs == 12),
            "expected foreground Launch to get full 12 cores: {entries:?}"
        );

        // Releasing lets Launch finish and resumes the 3 deferred background builds.
        bench.touch("go");
        until("all builds ready after preemption", || {
            [&rom_fg, &rom_a, &rom_b, &rom_c]
                .iter()
                .all(|rom| manager.phase(rom) == Some(Phase::Ready))
        });
    }

    /// Regression for #1438 Codex R3: a panic during off-lock pre-warm scanning
    /// must cleanly unwind via RAII Drop guards, clearing `prewarm_scan_in_flight`,
    /// `prewarm_scan_workers`, and `scans` so subsequent pre-warms are never wedged.
    #[test]
    fn prewarm_scan_panic_unwind_cleans_up_in_flight_and_worker_accounting() {
        let bench = Bench::new(&format!("game native\n{BUILT}"));
        let rom = bench.rom("panic_prewarm.z64", 120);
        bench.profile().set_automatic(true).unwrap();
        let manager = bench.automatic(REVISION);

        let panicked_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let panicked_flag = Arc::clone(&panicked_once);
        *manager
            .shared
            .prewarm_scan_hook
            .lock()
            .expect("hook lock") = Some(Arc::new(move |_| {
            if !panicked_flag.swap(true, std::sync::atomic::Ordering::SeqCst) {
                panic!("synthetic prewarm scan panic");
            }
        }));

        manager.prewarm(rom.clone());
        until("panic unwind cleaned up prewarm accounting", || {
            let state = manager.shared.state();
            panicked_once.load(std::sync::atomic::Ordering::SeqCst)
                && state.prewarm_scan_workers == 0
                && state.scans == 0
                && state.prewarm_scan_in_flight.is_empty()
                && manager
                    .shared
                    .prewarm_scan_active
                    .load(std::sync::atomic::Ordering::SeqCst)
                    == 0
        });

        // A follow-up prewarm of the same ROM is not wedged and completes to Ready.
        manager.prewarm(rom.clone());
        until("follow-up prewarm succeeded after panic recovery", || {
            manager.phase(&rom) == Some(Phase::Ready)
        });
    }


    /// B1 regression: Cancel All arriving while both pre-warm hashing and shelf
    /// scanning are actively in-flight off-lock must suppress automatic re-enqueue
    /// across both scan completions and `replan()` until an explicit user request.
    #[test]
    fn cancel_all_during_in_flight_prewarm_and_shelf_scan_never_restarts_builds() {
        use std::sync::Barrier;

        let bench = Bench::new(&format!("echo $$ >> $B/started\ngame native\n{BUILT}"));
        let rom_prewarm = bench.rom("b1_prewarm.z64", 130);
        let rom_shelf = bench.rom("b1_shelf.z64", 131);
        bench.profile().set_automatic(true).unwrap();
        let manager = bench.automatic(REVISION);

        let prewarm_entered = Arc::new(Barrier::new(2));
        let prewarm_release = Arc::new(Barrier::new(2));
        let pw_in = Arc::clone(&prewarm_entered);
        let pw_out = Arc::clone(&prewarm_release);
        let pw_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        *manager.shared.prewarm_scan_hook.lock().unwrap() = Some(Arc::new(move |_| {
            if !pw_once.swap(true, std::sync::atomic::Ordering::SeqCst) {
                pw_in.wait();
                pw_out.wait();
            }
        }));

        let shelf_entered = Arc::new(Barrier::new(2));
        let shelf_release = Arc::new(Barrier::new(2));
        let sh_in = Arc::clone(&shelf_entered);
        let sh_out = Arc::clone(&shelf_release);
        let sh_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        *manager.shared.shelf_scan_hook.lock().unwrap() = Some(Arc::new(move |_| {
            if !sh_once.swap(true, std::sync::atomic::Ordering::SeqCst) {
                sh_in.wait();
                sh_out.wait();
            }
        }));

        // Drop a folder: shelf scan and prewarm scan both start hashing off-lock.
        manager.shelve(shelf(&[
            (&rom_shelf, Source::Added),
            (&rom_prewarm, Source::Added),
        ]));
        shelf_entered.wait();
        manager.prewarm(rom_prewarm.clone());
        prewarm_entered.wait();

        // Trigger Cancel All while BOTH off-lock scans are mid-hash!
        let _ = manager.cancel_all();

        // Release both scans and verify neither completion nor replan() starts a build.
        shelf_release.wait();
        prewarm_release.wait();
        until("all scans settled", || {
            let state = manager.shared.state();
            state.scans == 0 && state.prewarm_scan_workers == 0
        });
        std::thread::sleep(2 * PLAY_POLL);

        let snap = manager.build_queue_snapshot();
        assert!(snap.active.is_empty(), "active must stay empty after Cancel All");
        assert!(snap.waiting.is_empty(), "waiting must stay empty after Cancel All");
        assert_eq!(bench.count("started"), 0, "Cancel All must not restart cancelled builds");

        // An explicit user build request clears suppression and builds cleanly.
        manager.request([rom_prewarm.clone()]);
        until("explicit request built after Cancel All", || {
            manager.phase(&rom_prewarm) == Some(Phase::Ready)
        });
    }

    /// B1 follow-up regression: a fresh explicit reimport (`prewarm`) arriving
    /// AFTER `cancel_all()` while the old cancelled prewarm scan is still
    /// in-flight off-lock must refresh the scan's intent epoch so the fresh
    /// reimport succeeds instead of being dropped and re-suppressed.
    #[test]
    fn fresh_reimport_during_in_flight_cancelled_prewarm_scan_is_not_suppressed() {
        use std::sync::Barrier;

        let bench = Bench::new(&format!("game native\n{BUILT}"));
        let rom = bench.rom("b1_reimport.z64", 144);
        bench.profile().set_automatic(true).unwrap();
        let manager = bench.automatic(REVISION);

        let scan_entered = Arc::new(Barrier::new(2));
        let scan_release = Arc::new(Barrier::new(2));
        let s_in = Arc::clone(&scan_entered);
        let s_out = Arc::clone(&scan_release);
        let once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        *manager.shared.prewarm_scan_hook.lock().unwrap() = Some(Arc::new(move |_| {
            if !once.swap(true, std::sync::atomic::Ordering::SeqCst) {
                s_in.wait();
                s_out.wait();
            }
        }));

        // 1. Start prewarm scan and block it off-lock.
        manager.prewarm(rom.clone());
        scan_entered.wait();

        // 2. Cancel All while the scan is in-flight.
        let _ = manager.cancel_all();

        // 3. User explicitly reimports the same ROM while the old scan is still blocked.
        manager.prewarm(rom.clone());

        // 4. Release the old scan -> it must admit the fresh reimport cleanly.
        scan_release.wait();
        until("fresh reimport built cleanly after stale scan finished", || {
            manager.phase(&rom) == Some(Phase::Ready)
        });
        assert!(
            !manager
                .shared
                .state()
                .auto_suppressed
                .contains(&EffectiveRomSource::BaseRom(rom))
        );
    }

    /// FN64-564 regression: a stale epoch-E shelf scan completing AFTER
    /// `cancel_all()` (epoch E+1) and a fresh explicit reimport that already
    /// finished prewarm + compile + trial to `Phase::Ready` (leaving no
    /// in-flight prewarm or running/waiting job) must NOT reinsert
    /// `auto_suppressed`, so a subsequent automatic refresh (`replan()`) IS
    /// scheduled. A later `cancel_all()` (epoch E+2) still legitimately
    /// suppresses automatic refreshes, and removing the target from the shelf
    /// prunes `fresh_intent_epoch`.
    #[test]
    fn late_stale_shelf_scan_preserves_fresh_intent_and_allows_subsequent_refresh() {
        use std::sync::Barrier;

        let bench = Bench::new(
            r#"OBS_FIELD=""
if [ -n "$AS_OBSERVED_STORE" ]; then
  DIGEST=$(sed -n 's/.*"plan_sha256"[[:space:]]*:[[:space:]]*"\([0-9a-f]\{64\}\)".*/\1/p' "$AS_OBSERVED_STORE/plan.json" | head -n 1)
  OBS_FIELD=",\"observed_plan_digest\":\"$DIGEST\""
fi
game native
echo "{\"schema\":\"fn64.aot-probe.build.v1\",\"status\":\"built\",\"rom_sha256\":\"$SHA\",\"timing_revision\":\"$AS_CLOCK\",\"fn64_sha\":\"0123abcd\",\"dirty\":\"false\",\"profile\":\"$AS_PROFILE\",\"overlay_policy\":\"$AS_OVERLAYS\",\"build_secs\":1.0${OBS_FIELD}}"
"#,
        );
        let rom = bench.rom("fresh_intent_late_shelf_scan.z64", 145);
        let target = EffectiveRomSource::BaseRom(rom.clone());
        let sha = rom_sha256(&rom).unwrap();
        let cache = bench.cache(REVISION);
        bench.profile().set_automatic(true).unwrap();
        let manager = bench.automatic(REVISION);

        let shelf_entered = Arc::new(Barrier::new(2));
        let shelf_release = Arc::new(Barrier::new(2));
        let sh_in = Arc::clone(&shelf_entered);
        let sh_out = Arc::clone(&shelf_release);
        let once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        *manager.shared.shelf_scan_hook.lock().unwrap() = Some(Arc::new(move |_| {
            if !once.swap(true, std::sync::atomic::Ordering::SeqCst) {
                sh_in.wait();
                sh_out.wait();
            }
        }));

        let initial_epoch = manager.shared.state().cancel_all_epoch;

        // 1. Shelf scan starts at epoch E and blocks off-lock before completing.
        manager.shelve(shelf(&[(&rom, Source::Added)]));
        shelf_entered.wait();

        // 2. CancelAllNativeBuilds bumps epoch to E+1 and suppresses the target.
        let _ = manager.cancel_all();
        {
            let state = manager.shared.state();
            assert_eq!(state.cancel_all_epoch, initial_epoch + 1);
            assert!(state.auto_suppressed.contains(&target));
        }

        // 3. Fresh explicit reimport completes all the way to Phase::Ready with
        //    no in-flight prewarm and no running/waiting build remaining.
        manager.prewarm(rom.clone());
        until(
            "fresh reimport completed to Ready with no in-flight prewarm or build",
            || {
                let state = manager.shared.state();
                state.phases.get(&target) == Some(&Phase::Ready)
                    && state.running.is_empty()
                    && state.waiting.is_empty()
                    && state.prewarm_scan_queued.is_empty()
                    && state.prewarm_scan_in_flight.is_empty()
                    && state.prewarm_scan_workers == 0
                    && cache.standing(&sha) == Standing::Current
            },
        );
        {
            let state = manager.shared.state();
            assert_eq!(state.scans, 1, "only the blocked epoch-E shelf scan should remain");
            assert_eq!(
                state.fresh_intent_epoch.get(&target).copied(),
                Some(initial_epoch + 1)
            );
        }

        // 4. Release the stale epoch-E shelf scan to finish last.
        shelf_release.wait();
        until("stale shelf scan finished", || {
            manager.shared.state().scans == 0
        });

        // 5. Assert target is NOT in auto_suppressed after the stale scan ends.
        assert!(
            !manager.shared.state().auto_suppressed.contains(&target),
            "stale epoch-E shelf scan must not reinsert auto_suppressed after fresh reimport"
        );

        // 6. Trigger an automatic observed-plan refresh via recheck() -> replan()
        //    and assert it IS scheduled and promoted cleanly.
        let plan1 = write_test_observed_plan(
            &cache.observed_dir(&sha),
            &sha,
            0x8000_5000,
            &"d".repeat(64),
        );
        assert_eq!(cache.standing(&sha), Standing::RefreshObserved);
        manager.recheck(&rom).unwrap();
        until("subsequent automatic refresh scheduled and promoted via replan()", || {
            let state = manager.shared.state();
            cache.standing(&sha) == Standing::Current
                && state.running.is_empty()
                && state.waiting.is_empty()
                && cache.read_receipt(&sha).is_some_and(|r| {
                    r.identity.observed_plan_digest == ObservedPlanDigest(Some(plan1.clone()))
                })
        });

        // 7. A later CancelAllNativeBuilds (epoch E+2) still legitimately
        //    suppresses subsequent automatic refreshes.
        let _ = manager.cancel_all();
        {
            let state = manager.shared.state();
            assert_eq!(state.cancel_all_epoch, initial_epoch + 2);
            assert!(state.auto_suppressed.contains(&target));
            assert!(!state.fresh_intent_epoch.contains_key(&target));
        }
        let _plan2 = write_test_observed_plan(
            &cache.observed_dir(&sha),
            &sha,
            0x8000_6000,
            &"e".repeat(64),
        );
        assert_eq!(cache.standing(&sha), Standing::RefreshObserved);
        manager.recheck(&rom).unwrap();
        std::thread::sleep(2 * PLAY_POLL);
        assert_eq!(
            cache.standing(&sha),
            Standing::RefreshObserved,
            "newer Cancel All must suppress automatic refresh"
        );
        let snap = manager.build_queue_snapshot();
        assert!(snap.active.is_empty() && snap.waiting.is_empty());

        // 8. Fresh intent recorded again clears suppression, finishes the
        //    refresh build, and is pruned cleanly when the target leaves the
        //    shelf, keeping `fresh_intent_epoch` bounded.
        manager.request([rom.clone()]);
        assert_eq!(
            manager
                .shared
                .state()
                .fresh_intent_epoch
                .get(&target)
                .copied(),
            Some(initial_epoch + 2)
        );
        until("explicit request refresh settled", || {
            let state = manager.shared.state();
            cache.standing(&sha) == Standing::Current
                && state.running.is_empty()
                && state.waiting.is_empty()
        });
        manager.shelve(Vec::new());
        until("shelf prune completed", || {
            manager.shared.state().scans == 0
        });
        assert!(
            manager.shared.state().fresh_intent_epoch.is_empty(),
            "fresh_intent_epoch must prune entries once targets leave the shelf"
        );
    }

    /// B2 regression: active compiler job sum must never exceed
    /// `default_shard_compile_jobs(cores)` on staggered arrival or live `1 -> 2`
    /// concurrency switches, and promoting a running background build to foreground
    /// Launch must restart it with full cores and foreground priority.
    #[test]
    fn core_budget_never_exceeded_on_staggered_arrival_concurrency_switch_or_foreground_promotion()
    {
        let bench = Bench::new(&format!(
            "echo \"$SHA:$FN64_RECOMPILE_JOBS\" >> $B/jobs.log\n\
             {WAIT}\
             game native\n{BUILT}"
        ));
        let make_12_core = || {
            let root = bench.dir.path();
            let engine_dir = bench.engine_dir();
            let engine = Engine {
                discover_bin: engine_dir.join(BUILDER),
                shell_jsonl: engine_dir.join(HOST_RECORDS),
                rlib_dir: engine_dir.join("target").join("release").join("deps"),
                dir: engine_dir,
                toolchain_bin: PathBuf::from("/usr/bin"),
                free_space_floor: 1,
                free_space: |_| Ok(1),
                trial_patience: Duration::from_secs(3600),
                _in_use_lock: None,
            };
            AotManager::with_engine_paths_and_cores(
                bench.cache(REVISION),
                ProfilePaths::resolve(Some(root)),
                Ok(engine),
                bench.profile(),
                BesideGame::Hold,
                Play::Nothing,
                12,
                || {},
            )
        };

        // (a) Staggered arrival under Auto (2 slots on 12 cores): A starts
        // pre-budgeted at 5 jobs, then B arrives and starts at 5 jobs without
        // churning A, so A + B run at 5 + 5 = 10 <= 10 (never 10 + 5 = 15).
        bench
            .profile()
            .set_build_concurrency(BuildConcurrency::Auto)
            .unwrap();
        let manager = make_12_core();
        let rom_a = bench.rom("b2_a.z64", 132);
        let rom_b = bench.rom("b2_b.z64", 133);
        manager.request([rom_a.clone()]);
        until("A started alone pre-budgeted at 5 jobs", || {
            let snap = manager.build_queue_snapshot();
            snap.active.len() == 1 && snap.active[0].compiler_jobs == 5 && bench.count("started") == 2
        });

        manager.request([rom_b.clone()]);
        until("A and B running at 5 + 5 <= 10 without restarting A", || {
            let snap = manager.build_queue_snapshot();
            let total: usize = snap.active.iter().map(|a| a.compiler_jobs).sum();
            assert!(
                total <= 10,
                "active compiler_jobs exceeded budget 10: total={total}, active={:?}",
                snap.active
            );
            snap.active.len() == 2
                && snap.active.iter().all(|a| a.compiler_jobs == 5)
                && bench.count("started") == 4
        });

        // (c) Foreground Launch promotion of an already-running 5-job background
        // build (rom_a) must preempt rom_b AND restart rom_a with full 12 cores!
        manager.launch(rom_a.clone(), false);
        until("rom_a promoted to 12-core foreground launch", || {
            let snap = manager.build_queue_snapshot();
            snap.active.len() == 1
                && snap.active[0].path == rom_a
                && snap.active[0].compiler_jobs == 12
                && matches!(snap.active[0].reason, Reason::Launch { .. })
                && snap.waiting.len() == 1
                && snap.waiting[0].path == rom_b
        });
        let sha_a = rom_sha256(&rom_a).unwrap();
        until("jobs.log recorded 12-core foreground launch", || {
            std::fs::read_to_string(bench.dir.path().join("jobs.log"))
                .unwrap_or_default()
                .lines()
                .any(|line| line == format!("{sha_a}:12"))
        });

        // Cancel A & B before testing (b) live concurrency switch 1 -> 2.
        manager.stop(&rom_a);
        manager.stop(&rom_b);
        until("previous builds stopped", || {
            let state = manager.shared.state();
            state.running.is_empty() && state.waiting.is_empty()
        });

        // (b) Live concurrency switch 1 -> 2 while C runs with 10 jobs and D waits.
        manager.set_concurrency(BuildConcurrency::One).unwrap();
        let rom_c = bench.rom("b2_c.z64", 134);
        let rom_d = bench.rom("b2_d.z64", 135);
        manager.request([rom_c.clone(), rom_d.clone()]);
        until("C running at 10 jobs with D waiting", || {
            let snap = manager.build_queue_snapshot();
            snap.active.len() == 1
                && snap.active[0].path == rom_c
                && snap.active[0].compiler_jobs == 10
                && snap.waiting.len() == 1
        });

        manager.set_concurrency(BuildConcurrency::Two).unwrap();
        until("live 1->2 switch reconciled C and D to 5 + 5 <= 10", || {
            let snap = manager.build_queue_snapshot();
            let total: usize = snap.active.iter().map(|a| a.compiler_jobs).sum();
            assert!(
                total <= 10,
                "live 1->2 switch exceeded budget 10: total={total}, active={:?}",
                snap.active
            );
            snap.active.len() == 2 && snap.active.iter().all(|a| a.compiler_jobs == 5)
        });
    }

    /// B2 follow-up regression: a build started at gameplay pace
    /// (`Pace::Background`, reduced jobs) during `Play::Solo` must restart at
    /// `Pace::Full` with full cores and foreground priority once solo play ends
    /// and the user clicks Play (`Reason::Launch`).
    #[test]
    fn solo_play_background_build_promoted_to_launch_restarts_at_full_pace_and_cores() {
        let bench = Bench::new(&format!(
            "echo \"$SHA:$FN64_RECOMPILE_JOBS\" >> $B/jobs.log\n\
             {WAIT}\
             game native\n{BUILT}"
        ));
        let root = bench.dir.path();
        let engine_dir = bench.engine_dir();
        let engine = Engine {
            discover_bin: engine_dir.join(BUILDER),
            shell_jsonl: engine_dir.join(HOST_RECORDS),
            rlib_dir: engine_dir.join("target").join("release").join("deps"),
            dir: engine_dir,
            toolchain_bin: PathBuf::from("/usr/bin"),
            free_space_floor: 1,
            free_space: |_| Ok(1),
            trial_patience: Duration::from_secs(3600),
            _in_use_lock: None,
        };
        let manager = AotManager::with_engine_paths_and_cores(
            bench.cache(REVISION),
            ProfilePaths::resolve(Some(root)),
            Ok(engine),
            bench.profile(),
            BesideGame::Background,
            Play::Solo,
            12,
            || {},
        );
        let rom = bench.rom("b2_solo_bg.z64", 145);
        let sha = rom_sha256(&rom).unwrap();

        // Start during solo play -> runs at Pace::Background with reduced jobs.
        manager.request([rom.clone()]);
        until("started at Pace::Background with reduced jobs during Play::Solo", || {
            let state = manager.shared.state();
            state.running.iter().any(|r| {
                !r.cancelled
                    && r.build.job.key == EffectiveRomSource::BaseRom(rom.clone())
                    && r.build.pace == Pace::Background
                    && r.compiler_jobs < 12
                    && !r.foreground_process
            })
        });

        // Solo play ends, then user clicks Play (Reason::Launch) -> must restart
        // at Pace::Full with all 12 cores and foreground priority.
        manager.set_play(Play::Nothing);
        manager.launch(rom.clone(), false);
        until("promoted to Pace::Full with 12 cores and foreground priority", || {
            let state = manager.shared.state();
            state.running.iter().any(|r| {
                !r.cancelled
                    && r.build.job.key == EffectiveRomSource::BaseRom(rom.clone())
                    && r.build.pace == Pace::Full
                    && r.compiler_jobs == 12
                    && r.foreground_process
                    && matches!(r.build.job.reason, Reason::Launch { .. })
            })
        });
        until("jobs.log recorded 12-core foreground launch after solo background start", || {
            std::fs::read_to_string(bench.dir.path().join("jobs.log"))
                .unwrap_or_default()
                .lines()
                .any(|line| line == format!("{sha}:12"))
        });
    }

    /// B3 regression: normal worker retirement must be atomic with empty-queue
    /// detection (no lost worker), and a worker panic unwind while more items
    /// remain queued must spawn a replacement worker to drain the queue.
    #[test]
    fn prewarm_worker_retirement_and_panic_unwind_never_strand_queued_targets() {
        use std::sync::Barrier;

        let bench = Bench::new(&format!("game native\n{BUILT}"));
        let rom_a = bench.rom("b3_retire_a.z64", 136);
        let rom_b = bench.rom("b3_retire_b.z64", 137);
        bench.profile().set_automatic(true).unwrap();
        let manager = bench.automatic(REVISION);

        // (a) Pause the sole worker immediately after atomic retirement (after
        // it dropped `state` with `prewarm_scan_workers == 0`), then submit rom_b.
        // A fresh worker must spawn and process rom_b without stranding it.
        let retired_hit = Arc::new(Barrier::new(2));
        let retired_go = Arc::new(Barrier::new(2));
        let r_in = Arc::clone(&retired_hit);
        let r_out = Arc::clone(&retired_go);
        let r_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        *manager.shared.prewarm_worker_retire_hook.lock().unwrap() = Some(Arc::new(move || {
            if !r_once.swap(true, std::sync::atomic::Ordering::SeqCst) {
                r_in.wait();
                r_out.wait();
            }
        }));

        manager.prewarm(rom_a.clone());
        retired_hit.wait();
        manager.prewarm(rom_b.clone());
        retired_go.wait();

        until("rom_a and rom_b both finished after atomic worker retirement", || {
            manager.phase(&rom_a) == Some(Phase::Ready)
                && manager.phase(&rom_b) == Some(Phase::Ready)
        });

        // (b) Panic unwind with remaining queued targets: both workers panic on
        // rom_p1 and rom_p2 while rom_p3 is queued; Drop guard respawns a worker
        // and rom_p3 is never stranded.
        let rom_p1 = bench.rom("b3_panic_1.z64", 138);
        let rom_p2 = bench.rom("b3_panic_2.z64", 139);
        let rom_p3 = bench.rom("b3_panic_3.z64", 140);
        let p1_key = EffectiveRomSource::BaseRom(rom_p1.clone());
        let p2_key = EffectiveRomSource::BaseRom(rom_p2.clone());
        *manager.shared.prewarm_scan_hook.lock().unwrap() = Some(Arc::new(move |target| {
            if target == &p1_key || target == &p2_key {
                panic!("synthetic prewarm worker unwind");
            }
        }));

        manager.prewarm_batch([rom_p1, rom_p2, rom_p3.clone()]);
        until("replacement worker drained rom_p3 after panic unwind", || {
            manager.phase(&rom_p3) == Some(Phase::Ready)
        });
        until("all prewarm workers cleaned up", || {
            let state = manager.shared.state();
            state.prewarm_scan_workers == 0
                && state.scans == 0
                && state.prewarm_scan_in_flight.is_empty()
                && state.prewarm_scan_queue.is_empty()
        });
    }

    /// B4 regression: individually removing (`stop`) a queued background refresh
    /// build on an already-`Ready` game must remove it from the queue without
    /// requeuing while preserving `Phase::Ready` and the cached executable.
    #[test]
    fn stop_removes_queued_refresh_build_while_preserving_ready_native_build() {
        let bench = Bench::new(&format!(
            "case \"$ROM\" in *blocker*) {WAIT};; esac\ngame native\n{BUILT}"
        ));
        let blocker = bench.rom("b4_blocker.z64", 140);
        let rom = bench.rom("b4_refresh.z64", 141);
        let sha = rom_sha256(&rom).unwrap();
        let cache = bench.cache(REVISION);
        let initial_exe = bench.dir.path().join("b4_initial_exe");
        std::fs::copy(bench.dir.path().join("game.sh"), &initial_exe).unwrap();
        cache.publish(&sha, &initial_exe, 1.0).unwrap();
        let _digest = write_test_observed_plan(
            &cache.observed_dir(&sha),
            &sha,
            0x8000_2000,
            &"a".repeat(64),
        );
        assert_eq!(cache.standing(&sha), Standing::RefreshObserved);

        bench.profile().set_automatic(true).unwrap();
        bench
            .profile()
            .set_build_concurrency(BuildConcurrency::One)
            .unwrap();
        let manager = bench.automatic(REVISION);
        // Occupy the single active slot so the refresh build stays queued in `waiting`.
        manager.request([blocker.clone()]);
        until("blocker occupies single build slot", || {
            manager
                .build_queue_snapshot()
                .active
                .iter()
                .any(|a| a.path == blocker)
        });
        manager.shelve(shelf(&[(&rom, Source::Played)]));

        until("refresh build queued while game stays Ready", || {
            let snap = manager.build_queue_snapshot();
            manager.phase(&rom) == Some(Phase::Ready)
                && snap.waiting.iter().any(|w| w.path == rom)
        });

        // Individual Remove/Stop on the queued refresh item.
        manager.stop(&rom);
        bench.touch("go");
        until("blocker finished and refresh stayed removed", || {
            let snap = manager.build_queue_snapshot();
            snap.active.is_empty() && snap.waiting.is_empty()
        });
        std::thread::sleep(2 * PLAY_POLL);

        let snap = manager.build_queue_snapshot();
        assert!(
            snap.waiting.is_empty() && snap.active.is_empty(),
            "stopped refresh build must be removed and not requeued: {snap:?}"
        );
        assert_eq!(
            manager.phase(&rom),
            Some(Phase::Ready),
            "cached launch readiness must remain Ready"
        );
        assert!(
            cache.executable(&sha).is_file(),
            "cached native executable must stay intact"
        );
    }

    /// B6 regression: `linking` stage lines propagate to `Phase::Linking` /
    /// `BuildQueueStage::Linking`, and an active background refresh build on an
    /// already-`Ready` game reports its true live stage (`Compiling` / `Linking`,
    /// `< 100%`) instead of `Verifying 100%` while shelf phase stays `Ready`.
    #[test]
    fn linking_stage_and_refresh_build_live_stage_progress_accurately() {
        let bench = Bench::new(
            r#"OBS_FIELD=""
if [ -n "$AS_OBSERVED_STORE" ]; then
  DIGEST=$(sed -n 's/.*"plan_sha256"[[:space:]]*:[[:space:]]*"\([0-9a-f]\{64\}\)".*/\1/p' "$AS_OBSERVED_STORE/plan.json" | head -n 1)
  OBS_FIELD=",\"observed_plan_digest\":\"$DIGEST\""
fi
echo '{"schema":"fn64.aot-probe.stage.v1","stage":"compiling"}'
while [ ! -e "$B/to_link" ]; do sleep 0.01; done
echo '{"schema":"fn64.aot-probe.stage.v1","stage":"linking"}'
while [ ! -e "$B/to_finish" ]; do sleep 0.01; done
game upgraded
echo "{\"schema\":\"fn64.aot-probe.build.v1\",\"status\":\"built\",\"rom_sha256\":\"$SHA\",\"timing_revision\":\"$AS_CLOCK\",\"fn64_sha\":\"0123abcd\",\"dirty\":\"false\",\"profile\":\"$AS_PROFILE\",\"overlay_policy\":\"$AS_OVERLAYS\",\"build_secs\":1.0${OBS_FIELD}}"
"#,
        );
        let rom = bench.rom("b6_refresh_stage.z64", 142);
        let sha = rom_sha256(&rom).unwrap();
        let cache = bench.cache(REVISION);
        let initial_exe = bench.dir.path().join("b6_initial_exe");
        std::fs::copy(bench.dir.path().join("game.sh"), &initial_exe).unwrap();
        cache.publish(&sha, &initial_exe, 1.0).unwrap();
        let _digest = write_test_observed_plan(&cache.observed_dir(&sha), &sha, 0x8000_3000, &"b".repeat(64));

        bench.profile().set_automatic(true).unwrap();
        let manager = bench.automatic(REVISION);
        manager.shelve(shelf(&[(&rom, Source::Played)]));

        until("refresh build reports live Compiling stage (< 100%)", || {
            let snap = manager.build_queue_snapshot();
            snap.active.len() == 1
                && snap.active[0].path == rom
                && snap.active[0].stage == BuildQueueStage::Compiling
                && snap.active[0].progress_percent < 100
                && manager.phase(&rom) == Some(Phase::Ready)
        });

        bench.touch("to_link");
        until("refresh build reports live Linking stage (< 100%)", || {
            let snap = manager.build_queue_snapshot();
            snap.active.len() == 1
                && snap.active[0].path == rom
                && snap.active[0].stage == BuildQueueStage::Linking
                && snap.active[0].progress_percent >= 78
                && snap.active[0].progress_percent < 100
                && manager.phase(&rom) == Some(Phase::Ready)
        });

        bench.touch("to_finish");
        until("refresh build finished and promoted", || {
            let snap = manager.build_queue_snapshot();
            snap.active.is_empty() && snap.waiting.is_empty()
        });
        assert_eq!(manager.phase(&rom), Some(Phase::Ready));
    }

    /// B7 regression: cancelling a passing refresh trial while it is actively
    /// blocked on `PUBLISH_LOCK` (`TryLockError::WouldBlock`) must roll back
    /// the persisted `attempts` increment in `refresh/trial.json`.
    #[test]
    fn cancelled_refresh_trial_waiting_on_publish_lock_rolls_back_attempts() {
        let bench = Bench::new("");
        let rom = bench.rom("b7_publish_lock.z64", 143);
        let sha = rom_sha256(&rom).unwrap();
        let cache = bench.cache(REVISION);
        let initial_exe = bench.dir.path().join("b7_initial_exe");
        std::fs::copy(bench.dir.path().join("game.sh"), &initial_exe).unwrap();
        std::fs::set_permissions(&initial_exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Publish active native build, then stage an executable refresh candidate ready for trial.
        cache.publish(&sha, &initial_exe, 1.0).unwrap();
        let _digest = write_test_observed_plan(
            &cache.observed_dir(&sha),
            &sha,
            0x8000_4000,
            &"c".repeat(64),
        );
        let staged = bench.dir.path().join("refresh_cand");
        std::fs::copy(bench.dir.path().join("game.sh"), &staged).unwrap();
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).unwrap();
        cache
            .stage(&staged, cache.identity_for(&sha), 1.0)
            .unwrap();
        cache.commit_refresh(&sha, &staged).unwrap();
        let refresh_build = cache
            .intact_refresh(&sha, &cache.identity_for(&sha))
            .expect("staged refresh candidate");
        assert_eq!(cache.standing(&sha), Standing::RefreshUntried);

        // Hold PUBLISH_LOCK exclusively so the passing refresh trial hits WouldBlock on it.
        let publish_lock = cache.lock_file(&sha, PUBLISH_LOCK).unwrap();
        publish_lock.lock().unwrap();

        bench.profile().set_automatic(true).unwrap();
        let manager = bench.automatic(REVISION);
        let hit_publish_lock = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hit_flag = Arc::clone(&hit_publish_lock);
        *manager.shared.lock_wait_hook.lock().unwrap() = Some(Arc::new(move |lock_name| {
            if lock_name == PUBLISH_LOCK {
                hit_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }));
        manager.shelve(shelf(&[(&rom, Source::Played)]));

        // Wait until the refresh trial actually PASSED and hit WouldBlock on PUBLISH_LOCK!
        until("passing refresh trial blocked on PUBLISH_LOCK", || {
            hit_publish_lock.load(std::sync::atomic::Ordering::SeqCst)
        });
        assert_eq!(
            cache
                .refresh_trials(&sha, &refresh_build.executable_sha256)
                .attempts,
            1,
            "persisted attempt must be 1 while blocked on PUBLISH_LOCK"
        );

        // Cancel All while PUBLISH_LOCK is still held by this test thread!
        assert_eq!(manager.cancel_all(), 1);
        until("cancelled refresh trial unwound and exited", || {
            manager.shared.state().running.is_empty()
        });

        // Verify rollback happened cleanly while PUBLISH_LOCK is still held.
        let rolled_back = cache.refresh_trials(&sha, &refresh_build.executable_sha256);
        assert_eq!(
            rolled_back.attempts, 0,
            "interrupted refresh trial waiting on PUBLISH_LOCK must roll back attempts"
        );
        assert!(rolled_back.passed.is_none());
        drop(publish_lock);
    }
}

#[cfg(test)]
mod cross_platform_tests {
    use super::*;

    #[test]
    fn executable_and_receipt_paths_match_platform_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().to_path_buf(), "rev1");
        let sha = "a".repeat(64);
        let expected_exe = format!("fn64-{sha}{}", std::env::consts::EXE_SUFFIX);
        assert_eq!(
            cache.executable(&sha).file_name().unwrap().to_str().unwrap(),
            expected_exe
        );
        assert_eq!(
            cache
                .refresh_executable(&sha)
                .file_name()
                .unwrap()
                .to_str()
                .unwrap(),
            expected_exe
        );
        assert_eq!(
            staged_receipt(&dir.path().join("game.exe")),
            dir.path().join("game.json")
        );
        assert_eq!(
            staged_receipt(&dir.path().join("game")),
            dir.path().join("game.json")
        );
    }

    #[test]
    fn replace_file_overwrites_existing_target_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("fresh.bin");
        let dst = dir.path().join("target.bin");
        std::fs::write(&dst, b"old-bytes").unwrap();
        std::fs::write(&src, b"new-bytes").unwrap();
        replace_file(&src, &dst).unwrap();
        assert!(!src.exists());
        assert_eq!(std::fs::read(&dst).unwrap(), b"new-bytes");
        assert!(old_replaced_path(&dst)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("target.bin.old."));
    }

    #[test]
    fn windows_transient_rename_classifier_matches_os_5_32_and_permission_denied() {
        assert!(is_windows_transient_rename_error(&std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "access denied",
        )));
        assert!(is_windows_transient_rename_error(
            &std::io::Error::from_raw_os_error(WINDOWS_ERROR_ACCESS_DENIED),
        ));
        assert!(is_windows_transient_rename_error(
            &std::io::Error::from_raw_os_error(WINDOWS_ERROR_SHARING_VIOLATION),
        ));
        assert!(!is_windows_transient_rename_error(&std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "missing",
        )));
        assert!(!is_windows_transient_rename_error(&std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "exists",
        )));
        assert!(!is_windows_transient_rename_error(&std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid",
        )));
    }

    #[test]
    fn windows_rename_retry_recovers_with_bounded_exponential_backoff() {
        let mut attempts = 0usize;
        let mut sleeps = Vec::new();
        retry_transient_rename_with(
            WINDOWS_RENAME_MAX_ATTEMPTS,
            WINDOWS_RENAME_BASE_DELAY,
            WINDOWS_RENAME_MAX_DELAY,
            || {
                attempts += 1;
                match attempts {
                    1 => Err(std::io::Error::from_raw_os_error(
                        WINDOWS_ERROR_SHARING_VIOLATION,
                    )),
                    2 => Err(std::io::Error::from_raw_os_error(
                        WINDOWS_ERROR_ACCESS_DENIED,
                    )),
                    3 => Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "defender scan lock",
                    )),
                    _ => Ok(()),
                }
            },
            |delay| sleeps.push(delay),
        )
        .unwrap();
        assert_eq!(attempts, 4);
        assert_eq!(
            sleeps,
            vec![
                Duration::from_millis(25),
                Duration::from_millis(50),
                Duration::from_millis(100),
            ]
        );
    }

    #[test]
    fn windows_rename_retry_fails_immediately_on_non_transient_and_bounds_exhaustion() {
        let mut non_transient_sleeps = Vec::new();
        let mut non_transient_attempts = 0usize;
        let err = retry_transient_rename_with(
            WINDOWS_RENAME_MAX_ATTEMPTS,
            WINDOWS_RENAME_BASE_DELAY,
            WINDOWS_RENAME_MAX_DELAY,
            || {
                non_transient_attempts += 1;
                Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "missing source",
                ))
            },
            |delay| non_transient_sleeps.push(delay),
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(non_transient_attempts, 1);
        assert!(non_transient_sleeps.is_empty());

        let mut exhausted_sleeps = Vec::new();
        let mut exhausted_attempts = 0usize;
        let err = retry_transient_rename_with(
            WINDOWS_RENAME_MAX_ATTEMPTS,
            WINDOWS_RENAME_BASE_DELAY,
            WINDOWS_RENAME_MAX_DELAY,
            || {
                exhausted_attempts += 1;
                Err(std::io::Error::from_raw_os_error(
                    WINDOWS_ERROR_SHARING_VIOLATION,
                ))
            },
            |delay| exhausted_sleeps.push(delay),
        )
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(WINDOWS_ERROR_SHARING_VIOLATION));
        assert_eq!(exhausted_attempts, WINDOWS_RENAME_MAX_ATTEMPTS);
        assert_eq!(
            exhausted_sleeps,
            vec![
                Duration::from_millis(25),
                Duration::from_millis(50),
                Duration::from_millis(100),
                Duration::from_millis(200),
                Duration::from_millis(400),
                Duration::from_millis(500),
                Duration::from_millis(500),
            ]
        );
    }

    #[test]
    fn replace_file_windows_semantics_retries_first_publish_and_move_aside_with_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("staged.exe");
        let dst = dir.path().join("fn64-game.exe");

        // Case 1: First publish (`dst` absent) transiently locked by Defender (OS error 32 -> 5 -> Ok).
        std::fs::write(&src, b"v1-exe").unwrap();
        let mut first_calls = 0usize;
        let mut first_sleeps = Vec::new();
        replace_file_with(
            &src,
            &dst,
            |from, to| {
                first_calls += 1;
                if first_calls == 1 {
                    return Err(std::io::Error::from_raw_os_error(
                        WINDOWS_ERROR_SHARING_VIOLATION,
                    ));
                }
                if first_calls == 2 {
                    return Err(std::io::Error::from_raw_os_error(
                        WINDOWS_ERROR_ACCESS_DENIED,
                    ));
                }
                std::fs::rename(from, to)
            },
            exists,
            remove_if_there,
            |delay| first_sleeps.push(delay),
        )
        .unwrap();
        assert_eq!(first_calls, 3);
        assert_eq!(
            first_sleeps,
            vec![Duration::from_millis(25), Duration::from_millis(50)]
        );
        assert_eq!(std::fs::read(&dst).unwrap(), b"v1-exe");
        assert!(!src.exists());

        // Case 2: Upgrade (`dst` exists) hits PermissionDenied on direct rename, moves `dst` aside,
        // retries Defender lock on `src -> dst`, and cleans up `.old.<pid>`.
        std::fs::write(&src, b"v2-exe").unwrap();
        let mut direct_failed = false;
        let mut src_to_dst_locks = 0usize;
        let mut upgrade_sleeps = Vec::new();
        replace_file_with(
            &src,
            &dst,
            |from, to| {
                if from == src && to == dst && !direct_failed {
                    direct_failed = true;
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "running exe",
                    ));
                }
                if from == src && to == dst && src_to_dst_locks < 2 {
                    src_to_dst_locks += 1;
                    return Err(std::io::Error::from_raw_os_error(
                        WINDOWS_ERROR_SHARING_VIOLATION,
                    ));
                }
                std::fs::rename(from, to)
            },
            exists,
            remove_if_there,
            |delay| upgrade_sleeps.push(delay),
        )
        .unwrap();
        assert_eq!(src_to_dst_locks, 2);
        assert_eq!(
            upgrade_sleeps,
            vec![Duration::from_millis(25), Duration::from_millis(50)]
        );
        assert_eq!(std::fs::read(&dst).unwrap(), b"v2-exe");
        assert!(!old_replaced_path(&dst).exists());

        // Case 3: Upgrade fails permanently on `src -> dst` after moving `dst` aside ->
        // restores `aside -> dst` cleanly so the previous executable is preserved.
        std::fs::write(&src, b"v3-broken").unwrap();
        let mut rollback_sleeps = Vec::new();
        let err = replace_file_with(
            &src,
            &dst,
            |from, to| {
                if from == src && to == dst {
                    return Err(std::io::Error::from_raw_os_error(
                        WINDOWS_ERROR_SHARING_VIOLATION,
                    ));
                }
                std::fs::rename(from, to)
            },
            exists,
            remove_if_there,
            |delay| rollback_sleeps.push(delay),
        )
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(WINDOWS_ERROR_SHARING_VIOLATION));
        assert_eq!(rollback_sleeps.len(), WINDOWS_RENAME_MAX_ATTEMPTS - 1);
        assert_eq!(std::fs::read(&dst).unwrap(), b"v2-exe");
        assert_eq!(std::fs::read(&src).unwrap(), b"v3-broken");
        assert!(!old_replaced_path(&dst).exists());

        // Case 4: Both commit (`src -> dst`) and rollback (`aside -> dst`) exhaust retries ->
        // keep `aside` intact on disk and surface commit error, restore error, and backup path.
        let aside = old_replaced_path(&dst);
        let mut exhausted_sleeps = Vec::new();
        let err = replace_file_with(
            &src,
            &dst,
            |from, to| {
                if from == src && to == dst {
                    return Err(std::io::Error::from_raw_os_error(
                        WINDOWS_ERROR_SHARING_VIOLATION,
                    ));
                }
                if from == aside && to == dst {
                    return Err(std::io::Error::from_raw_os_error(
                        WINDOWS_ERROR_ACCESS_DENIED,
                    ));
                }
                std::fs::rename(from, to)
            },
            exists,
            remove_if_there,
            |delay| exhausted_sleeps.push(delay),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("rollback restore") && msg.contains("previous backup preserved at"),
            "error must surface rollback failure and preserved backup: {msg}"
        );
        assert!(
            msg.contains(&aside.display().to_string()),
            "error must name preserved backup path {}: {msg}",
            aside.display()
        );
        assert!(
            msg.contains(&std::io::Error::from_raw_os_error(WINDOWS_ERROR_SHARING_VIOLATION).to_string())
                && msg.contains(&std::io::Error::from_raw_os_error(WINDOWS_ERROR_ACCESS_DENIED).to_string()),
            "error must contain both commit and restore errors: {msg}"
        );
        assert_eq!(
            exhausted_sleeps.len(),
            (WINDOWS_RENAME_MAX_ATTEMPTS - 1) * 2
        );
        assert_eq!(std::fs::read(&aside).unwrap(), b"v2-exe");
        assert_eq!(std::fs::read(&src).unwrap(), b"v3-broken");
        assert!(!dst.exists());
    }

    #[test]
    fn engine_open_checks_platform_rustc_and_configure_sets_env() {
        let dir = tempfile::tempdir().unwrap();
        let engine_dir = dir.path().join("engine");
        let toolchain_bin = dir.path().join("toolchain").join("bin");
        std::fs::create_dir_all(&engine_dir).unwrap();
        std::fs::create_dir_all(&toolchain_bin).unwrap();
        let manifest = serde_json::json!({
            "revision": "0123abcd",
            "toolchain_bin": toolchain_bin,
        });
        std::fs::write(
            engine_dir.join(ENGINE_MANIFEST),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let missing = Engine::open_dir(engine_dir.clone(), "0123abcd")
            .err()
            .expect("missing rustc must fail");
        assert!(missing.contains(INSTALL_REMEDY), "{missing}");

        let rustc = toolchain_bin.join(native_executable_name("rustc"));
        std::fs::write(&rustc, b"stub").unwrap();
        // A non-executable / unverified stub must be rejected by real `open_dir`.
        assert!(Engine::open_dir(engine_dir.clone(), "0123abcd").is_err());

        let probe = setup_plan::test_support::MockProbe::new(
            if cfg!(windows) {
                setup_plan::HostOs::Windows
            } else if cfg!(target_os = "macos") {
                setup_plan::HostOs::MacOs
            } else {
                setup_plan::HostOs::Linux
            },
            if cfg!(target_arch = "aarch64") {
                setup_plan::HostArch::Aarch64
            } else {
                setup_plan::HostArch::X86_64
            },
        )
        .with_file(&rustc.to_string_lossy(), "stub")
        .with_cmd(
            &rustc.to_string_lossy(),
            &["--version"],
            true,
            "rustc 1.100.0 (test 2026-06-01)\n",
            "",
        );
        let engine = Engine::open_dir_with_probe(engine_dir.clone(), "0123abcd", &probe).unwrap();
        let identity = CacheIdentity {
            timing_revision: "block".to_owned(),
            engine_revision: "0123abcd".to_owned(),
            profile: PROFILE.to_owned(),
            overlays: OVERLAYS.to_owned(),
            capture_policy: CapturePolicy::None,
            observed_plan_digest: ObservedPlanDigest::none(),
        };
        let scratch = dir.path().join("scratch");
        let cmd = engine.command(
            &identity,
            &dir.path().join("rom.z64"),
            &dir.path().join(native_executable_name("game")),
            &scratch,
            None,
            2,
            Pace::Full,
            false,
        );
        let envs: HashMap<_, _> = cmd
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_string_lossy().into_owned(), v?.to_owned())))
            .collect();
        assert_eq!(envs.get("TMPDIR").map(PathBuf::from), Some(scratch.clone()));
        #[cfg(windows)]
        {
            assert_eq!(envs.get("TEMP").map(PathBuf::from), Some(scratch.clone()));
            assert_eq!(envs.get("TMP").map(PathBuf::from), Some(scratch.clone()));
            assert_eq!(cmd.get_program(), engine_dir.join(BUILDER).as_os_str());
        }
        let path_entries: Vec<PathBuf> =
            std::env::split_paths(envs.get("PATH").expect("PATH set")).collect();
        assert_eq!(path_entries.first(), Some(&toolchain_bin));
        assert_eq!(
            envs.get("RUSTC").map(PathBuf::from),
            Some(toolchain_bin.join(native_executable_name("rustc")))
        );
    }

    #[test]
    fn scratch_revision_dir_sanitizes_and_caps_prefix() {
        assert_eq!(
            scratch_revision_dir("53b52889c54ef4df11b0f464cf95624d7428c5d9"),
            "53b52889c5"
        );
        assert_eq!(scratch_revision_dir("0123abcd"), "0123abcd");
        assert_eq!(scratch_revision_dir("../bad/rev.1"), "badrev1");
        assert_eq!(scratch_revision_dir(""), "none");
        assert_eq!(scratch_revision_dir(".../\\"), "none");
    }

    #[test]
    fn windows_aot_paths_stay_strictly_below_max_path_guard() {
        let rom_sha = "a".repeat(64);
        let revision = "b".repeat(40);
        let shard_hash = "c".repeat(64);
        let rev_dir = scratch_revision_dir(&revision);
        let shard_rlib = format!("libfn64_s_{}.rlib", &shard_hash[..24]);

        for appdata_root in [
            r"C:\Users\very_long_windows_user_name\AppData\Roaming\fn64",
            r"C:\Users\very_long_windows_user_name_01\AppData\Roaming\fn64",
        ] {
            let old_shard_rlib = format!(
                r"{appdata_root}\aot-cache\{rom_sha}\scratch\{revision}\fn64-rom-recompile-rlib-cache-v1\libfn64_shard_{shard_hash}.rlib"
            );
            let new_shard_rlib = format!(
                r"{appdata_root}\aot-cache\{rom_sha}\{SCRATCH_DIR}\{rev_dir}\{SHARD_CACHE}\{shard_rlib}"
            );
            let new_shard_sidecar = format!("{new_shard_rlib}.sha256");
            let new_staged_rlib = format!(
                r"{appdata_root}\aot-cache\{rom_sha}\{SCRATCH_DIR}\{rev_dir}\{SHARD_CACHE}\.s-999999-99\{shard_rlib}"
            );
            let driver_natvis = format!(
                r"{appdata_root}\aot-cache\{rom_sha}\{STAGING_PREFIX}999999-99\fp-999999-99\generated_runner-0.natvis"
            );
            let driver_exe = format!(
                r"{appdata_root}\aot-cache\{rom_sha}\{STAGING_PREFIX}999999-99\fp-999999-99\generated_runner.exe"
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

    #[cfg(not(windows))]
    #[test]
    fn foreground_launch_skips_nice_while_background_keeps_throttling() {
        let fg = command_with_pace(Path::new("/bin/echo"), Pace::Full, true);
        assert_eq!(fg.get_program(), std::ffi::OsStr::new("/bin/echo"));
        let shelf = command_with_pace(Path::new("/bin/echo"), Pace::Full, false);
        assert_eq!(shelf.get_program(), std::ffi::OsStr::new("/usr/bin/nice"));
    }
}
