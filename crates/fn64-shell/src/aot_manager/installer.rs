//! Detect-first, zero-startup-network layered Native AOT installer core.
//!
//! Security and lifecycle invariants:
//! - Zero network calls on launch or probe; downloads fire ONLY on explicit
//!   user action ("Enable Native Speed").
//! - Consumes `NativeSetupPlan` to download the strict minimum delta:
//!   - Ready -> zero network requests.
//!   - Local `rustc 1.100.0` + host linker present -> Layer 1 engine pack only.
//!   - Missing `rustc 1.100.0` (or Windows without MSVC -> `windows-gnullvm`) ->
//!     Layer 2 compiler pack (cached independently under
//!     `toolchains/rustc-1.100.0-<target>/` and reused across updates) + Layer 1.
//!   - macOS missing Apple CLT -> launches `xcode-select --install` behind a
//!     testable `CltLauncher` trait without touching the network.
//! - Strict HTTPS-only, zero-redirect, direct pinned-host transport policy in
//!   production (`fn64.app`). Loopback HTTP is strictly `#[cfg(test)]`-only.
//! - Pre-flight disk space check (`size_bytes + uncompressed_bytes + margin`)
//!   before downloading pack archives.
//! - Streaming download with hard `size_bytes` cap, cooperative cancellation
//!   (`AtomicBool`), and streaming SHA-256 verification before extraction.
//! - Safe atomic staging under `<data_dir>/.staging/aot-install-*` guarded by
//!   an exclusive advisory lockfile, extracting strictly under the manifest's
//!   `extract_subdir`, verifying strict `engine.json` v2 / `rustc 1.100.0`,
//!   checking cancellation right before commit, and atomically moving
//!   `<staging>/<extract_subdir>` into destination under an installer lock.
//! - Lock-coordinated age-gated staging sweep (never races active or suspended
//!   installs) and post-activation stale `aot-engine/<old-rev>` pruning (40-char
//!   hex revisions only, respecting peer shared use-locks, never touching the
//!   active revision or Layer 2 toolchains).

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufReader, Write};
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use fn64_net::{
    https_get_stream_with_policy, https_get_with_policy, validate_url_with_policy, HttpGetError,
    HttpPolicy,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::disk_space::free_space;
use super::engine_manifest::{
    resolve_engine_relative_path, ResolvedEngineManifest, ENGINE_MANIFEST_SCHEMA_V2,
};
use super::setup_plan::{
    cached_toolchain_dir_name, verify_exact_rustc_in_bin, AbiLane, EnvProbe, LayerId, LinkerKind,
    NativeSetupPlan, SetupStatus, SystemProbe, PINNED_RUSTC_VERSION,
    WINDOWS_GNULLVM_REQUIRED_WIN32_STUBS,
};
use super::zstd_tar::{extract_tar_zst_safely_with_prefix, ArchiveError};

pub const ENGINE_PACK_MANIFEST_SCHEMA: &str = "fn64.aot-engine-packs.v1";
pub const TOOLCHAIN_PACK_MANIFEST_SCHEMA: &str = "fn64.aot-toolchain-packs.v1";
pub const DEFAULT_PACK_BASE_URL: &str = "https://fn64.app/aot";

pub const MAX_MANIFEST_BYTES: usize = 256 * 1024;
pub const MAX_PACK_DOWNLOAD_BYTES: u64 = 512 * 1024 * 1024;
pub const MAX_PACK_UNCOMPRESSED_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const MAX_PACK_FILE_COUNT: u64 = 50_000;
pub const DISK_SPACE_SAFETY_MARGIN_BYTES: u64 = 64 * 1024 * 1024;

pub const MANIFEST_TIMEOUT: Duration = Duration::from_secs(15);
pub const PACK_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);
pub const STAGING_ROOT_DIR: &str = ".staging";
pub const STAGING_DIR_PREFIX: &str = "aot-install-";
pub const INSTALLER_PUBLISH_LOCK: &str = "installer.lock";
pub const STALE_STAGING_AGE: Duration = Duration::from_secs(30 * 60);

/// Direct static asset host for manifests and packs under strict zero-redirect
/// HTTPS policy (redirecting hosts such as `github.com` are rejected up front).
pub const MANIFEST_ALLOWED_HOSTS: &[&str] = &["fn64.app"];
pub const PACK_DOWNLOAD_ALLOWED_HOSTS: &[&str] = &["fn64.app"];

/// Single authoritative engine revision source for the in-app installer,
/// setup planner, and `AotManager` hot activation (`FN64_AOT_CACHE_REVISION`
/// only; never falls back to dev `FN64_BUILD_SHA`).
pub fn authoritative_engine_revision() -> Option<&'static str> {
    super::engine_revision()
}

pub const fn production_manifest_policy() -> HttpPolicy<'static> {
    HttpPolicy {
        allowed_hosts: MANIFEST_ALLOWED_HOSTS,
        max_redirects: 0,
        allow_loopback_http: false,
        require_standard_https_port: true,
    }
}

pub const fn production_pack_download_policy() -> HttpPolicy<'static> {
    HttpPolicy {
        allowed_hosts: PACK_DOWNLOAD_ALLOWED_HOSTS,
        max_redirects: 0,
        allow_loopback_http: false,
        require_standard_https_port: true,
    }
}

#[cfg(test)]
pub(crate) const fn test_loopback_policy() -> HttpPolicy<'static> {
    HttpPolicy {
        allowed_hosts: &[],
        max_redirects: 0,
        allow_loopback_http: true,
        require_standard_https_port: false,
    }
}

// -- Approved Layer 1 & Layer 2 Manifest Schemas (#1414) ---------------------

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct EnginePackManifest {
    pub schema: String,
    pub revision: String,
    pub rustc_version: String,
    pub engine_manifest_schema: String,
    pub artifacts: BTreeMap<String, EnginePackArtifact>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct EnginePackArtifact {
    pub pack_id: String,
    pub abi_lane: String,
    pub target_triple: String,
    pub os: String,
    pub arch: String,
    pub filename: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub uncompressed_bytes: u64,
    pub file_count: u64,
    pub extract_subdir: String,
    pub engine_manifest_schema: String,
    pub rustc_version: String,
    #[serde(default)]
    pub url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ToolchainPackManifest {
    pub schema: String,
    pub rustc_version: String,
    pub artifacts: BTreeMap<String, ToolchainPackArtifact>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ToolchainPackArtifact {
    pub pack_id: String,
    pub abi_lane: String,
    pub target_triple: String,
    pub os: String,
    pub arch: String,
    pub filename: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub uncompressed_bytes: u64,
    pub file_count: u64,
    pub extract_subdir: String,
    pub rustc_relpath: String,
    pub bundles_linker: bool,
    #[serde(default)]
    pub url: Option<String>,
}

// -- Errors & Progress Reporting ---------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum InstallerError {
    #[error("setup cancelled")]
    Cancelled,
    #[error("network request failed: {0}")]
    Http(#[from] HttpGetError),
    #[error("manifest JSON is invalid: {0}")]
    Json(#[from] serde_json::Error),
    #[error("manifest validation failed: {0}")]
    InvalidManifest(String),
    #[error("no native pack published for platform `{pack_id}`")]
    MissingArtifact { pack_id: String },
    #[error("not enough free disk space (need {required} bytes, only {available} bytes free)")]
    InsufficientDiskSpace { available: u64, required: u64 },
    #[error("download size mismatch: received {actual} bytes, expected {expected} bytes")]
    SizeMismatch { expected: u64, actual: u64 },
    #[error("SHA-256 verification failed for {filename} (expected {expected}, got {actual})")]
    DigestMismatch {
        filename: String,
        expected: String,
        actual: String,
    },
    #[error("archive extraction failed: {0}")]
    Archive(#[from] ArchiveError),
    #[error("installed pack verification failed: {0}")]
    VerificationFailed(String),
    #[error("native setup cannot run automatically: {0}")]
    NotAutoInstallable(String),
    #[error("filesystem error: {0}")]
    Io(#[from] io::Error),
}

impl InstallerError {
    /// Crisp user-facing message for the Native Build Center card.
    pub fn user_message(&self) -> String {
        match self {
            Self::Cancelled => "Native Speed setup cancelled.".to_owned(),
            Self::InsufficientDiskSpace {
                available,
                required,
            } => format!(
                "Not enough free disk space: need {} free, only {} available.",
                format_bytes_human(*required),
                format_bytes_human(*available)
            ),
            Self::DigestMismatch { filename, .. } => {
                format!("Security check failed: {filename} did not match its SHA-256 digest. Retry to download again.")
            }
            Self::SizeMismatch { .. } => {
                "Download ended early or size did not match manifest. Retry to download again."
                    .to_owned()
            }
            Self::Http(HttpGetError::Timeout) => {
                "Connection timed out while downloading Native Speed components. Check your connection and retry.".to_owned()
            }
            Self::Http(HttpGetError::Status(code)) => {
                format!("Download server returned HTTP {code}. Retry in a moment.")
            }
            Self::Http(
                HttpGetError::InvalidUrl
                | HttpGetError::DisallowedHost
                | HttpGetError::DisallowedPort
                | HttpGetError::RedirectDisallowed,
            ) => "Blocked unsafe download URL (HTTPS-only pinned host policy).".to_owned(),
            Self::Http(_) => {
                "Could not reach fn64 download server. Check your internet connection and retry."
                    .to_owned()
            }
            Self::MissingArtifact { pack_id } => {
                format!("No prebuilt Native Speed pack is available yet for {pack_id}.")
            }
            Self::Archive(ArchiveError::UncompressedSizeOverflow { .. }) => {
                "Blocked archive: uncompressed size exceeded the manifest limit.".to_owned()
            }
            Self::Archive(
                ArchiveError::UnsafePath { .. } | ArchiveError::DisallowedEntryType { .. },
            ) => "Blocked unsafe archive entry during extraction.".to_owned(),
            Self::Archive(err) => format!("Archive extraction failed: {err}"),
            Self::VerificationFailed(msg) => format!("Installed engine failed verification: {msg}"),
            Self::InvalidManifest(msg) => format!("Invalid release manifest: {msg}"),
            Self::Json(_) => "Could not parse the Native Speed release manifest.".to_owned(),
            Self::NotAutoInstallable(msg) => msg.clone(),
            Self::Io(err) => format!("Could not write Native Speed files to disk: {err}"),
        }
    }
}

/// Live installer phase reported to the Native Build Center UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallPhase {
    CheckingManifest,
    DownloadingToolchain,
    VerifyingToolchain,
    InstallingToolchain,
    DownloadingEngine,
    VerifyingEngine,
    InstallingEngine,
    Activating,
}

impl InstallPhase {
    pub const fn label(&self) -> &'static str {
        match self {
            Self::CheckingManifest => "Checking Native Speed packages...",
            Self::DownloadingToolchain => "Downloading Compiler...",
            Self::VerifyingToolchain => "Verifying Compiler...",
            Self::InstallingToolchain => "Installing Compiler...",
            Self::DownloadingEngine => "Downloading Engine...",
            Self::VerifyingEngine => "Verifying Engine...",
            Self::InstallingEngine => "Installing Engine...",
            Self::Activating => "Activating Native Speed...",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallProgress {
    pub phase: InstallPhase,
    pub received_bytes: u64,
    pub total_bytes: u64,
    pub step_index: u8,
    pub step_count: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallOutcome {
    pub downloaded_layer1: bool,
    pub downloaded_layer2: bool,
    pub installed_revision: Option<String>,
    pub engine_dir: Option<PathBuf>,
    pub toolchain_dir: Option<PathBuf>,
}

// -- Detect-First Delta Planner & Plain-English UI Copy ----------------------

/// Minimum action computed purely offline from `NativeSetupPlan`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallAction {
    AlreadyReady,
    InstallAppleClt,
    DownloadLayers {
        need_layer1: bool,
        need_layer2: bool,
        pack_id: &'static str,
        revision: String,
        target_triple: String,
        estimated_bytes: u64,
    },
    ManualRequired {
        reason: String,
        command_hint: Option<String>,
    },
}

/// Map `NativeSetupPlan`'s selected ABI lane to the #1414 manifest `pack_id`.
pub fn pack_id_for_plan(plan: &NativeSetupPlan) -> &'static str {
    match plan.abi_lane {
        AbiLane::X86_64UnknownLinuxGnu => "linux-x64",
        AbiLane::Aarch64UnknownLinuxGnu => "linux-arm64",
        AbiLane::Aarch64AppleDarwin => "macos-arm64",
        AbiLane::X86_64AppleDarwin => "macos-x64",
        AbiLane::WindowsGnullvm => "windows-gnullvm",
        AbiLane::WindowsMsvc => "windows-msvc",
    }
}

/// Compute the minimal install action from an offline `NativeSetupPlan`.
pub fn plan_install_delta(plan: &NativeSetupPlan, revision: Option<&str>) -> InstallAction {
    if plan.status == SetupStatus::Ready {
        return InstallAction::AlreadyReady;
    }

    let missing_clt = plan
        .missing_layers
        .iter()
        .any(|layer| layer.id == LayerId::MacosAppleClt);
    if missing_clt {
        return InstallAction::InstallAppleClt;
    }

    let missing_linux_prereqs = plan
        .missing_layers
        .iter()
        .find(|layer| matches!(layer.id, LayerId::LinuxLinker | LayerId::LinuxDevLibraries));
    if let Some(layer) = missing_linux_prereqs {
        let cmd = plan
            .remediation_steps
            .iter()
            .find_map(|step| step.command.clone());
        return InstallAction::ManualRequired {
            reason: layer.reason.clone(),
            command_hint: cmd,
        };
    }

    let need_layer1 = plan
        .missing_layers
        .iter()
        .any(|layer| layer.id == LayerId::Layer1Engine);
    let need_layer2 = plan.missing_layers.iter().any(|layer| {
        matches!(
            layer.id,
            LayerId::Layer2Toolchain | LayerId::WindowsGnullvmStubs
        )
    });

    if !need_layer1 && !need_layer2 {
        return InstallAction::AlreadyReady;
    }

    let Some(rev) = revision.filter(|r| !r.is_empty()) else {
        let cmd = match plan.abi_lane {
            AbiLane::WindowsMsvc | AbiLane::WindowsGnullvm => {
                "python scripts/install-desktop-app.py"
            }
            AbiLane::Aarch64AppleDarwin
            | AbiLane::X86_64AppleDarwin
            | AbiLane::X86_64UnknownLinuxGnu
            | AbiLane::Aarch64UnknownLinuxGnu => "scripts/install-desktop-app.sh",
        };
        return InstallAction::ManualRequired {
            reason: "This development build has no stamped release revision (FN64_AOT_CACHE_REVISION); install the local engine from your checkout to enable Native Speed."
                .to_owned(),
            command_hint: Some(cmd.to_owned()),
        };
    };

    let estimated_bytes: u64 = plan
        .missing_layers
        .iter()
        .filter(|layer| {
            matches!(
                layer.id,
                LayerId::Layer1Engine | LayerId::Layer2Toolchain | LayerId::WindowsGnullvmStubs
            )
        })
        .map(|layer| layer.estimated_download_bytes)
        .sum();

    InstallAction::DownloadLayers {
        need_layer1,
        need_layer2,
        pack_id: pack_id_for_plan(plan),
        revision: rev.to_owned(),
        target_triple: plan.target_triple.clone(),
        estimated_bytes,
    }
}

/// Plain-English Obsidian Cinema summary + optional detail for Native Build Center.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupPlanCopy {
    pub summary: String,
    pub detail: Option<String>,
}

pub fn describe_setup_plan(plan: &NativeSetupPlan, revision: Option<&str>) -> SetupPlanCopy {
    match plan_install_delta(plan, revision) {
        InstallAction::AlreadyReady => {
            let linker = short_linker_name(plan);
            SetupPlanCopy {
                summary: format!(
                    "Native Speed ready (Rust {} + {linker} detected).",
                    plan.pinned_rustc_version
                ),
                detail: None,
            }
        }
        InstallAction::InstallAppleClt => SetupPlanCopy {
            summary: "Install Apple Command Line Tools to enable Native Speed.".to_owned(),
            detail: Some(
                "macOS needs Apple's linker (`clang` and `ld`). After Apple's installer finishes, select Re-check."
                    .to_owned(),
            ),
        },
        InstallAction::DownloadLayers {
            need_layer1: true,
            need_layer2: false,
            ..
        } => {
            let linker = short_linker_name(plan);
            SetupPlanCopy {
                summary: format!(
                    "Rust {} + {linker} detected -- download Native Engine.",
                    plan.pinned_rustc_version
                ),
                detail: Some(
                    "Your local compiler and linker will be reused automatically (no compiler download needed)."
                        .to_owned(),
                ),
            }
        }
        InstallAction::DownloadLayers {
            need_layer1: false,
            need_layer2: true,
            ..
        } => SetupPlanCopy {
            summary: format!(
                "Native Engine present -- download Rust {} Compiler.",
                plan.pinned_rustc_version
            ),
            detail: Some(
                "The compiler is cached independently and reused across app updates.".to_owned(),
            ),
        },
        InstallAction::DownloadLayers {
            need_layer1: true,
            need_layer2: true,
            ..
        } => {
            let detail = if plan.abi_lane == AbiLane::WindowsGnullvm {
                "Includes self-contained linker stubs (no Visual Studio install needed) and reuses the compiler across updates."
            } else {
                "Compiler is cached independently and reused across app updates."
            };
            SetupPlanCopy {
                summary: "Download Native Engine + Compiler (compiler reused across updates)."
                    .to_owned(),
                detail: Some(detail.to_owned()),
            }
        }
        InstallAction::DownloadLayers {
            need_layer1: false,
            need_layer2: false,
            ..
        } => SetupPlanCopy {
            summary: "Native Speed ready.".to_owned(),
            detail: None,
        },
        InstallAction::ManualRequired {
            reason,
            command_hint,
        } => SetupPlanCopy {
            summary: reason,
            detail: command_hint.map(|cmd| format!("Install prerequisite first: {cmd}")),
        },
    }
}

fn short_linker_name(plan: &NativeSetupPlan) -> &'static str {
    match plan.detected_tools.linker.as_ref().map(|l| l.kind) {
        Some(LinkerKind::WindowsMsvc) => "MSVC",
        Some(LinkerKind::WindowsGnullvmBundled) => "bundled lld",
        Some(LinkerKind::MacosAppleClt) => "Apple CLT",
        Some(LinkerKind::LinuxSystemCc) => "system linker",
        None => match plan.abi_lane {
            AbiLane::WindowsMsvc => "MSVC",
            AbiLane::WindowsGnullvm => "gnullvm",
            AbiLane::Aarch64AppleDarwin | AbiLane::X86_64AppleDarwin => "Apple CLT",
            AbiLane::X86_64UnknownLinuxGnu | AbiLane::Aarch64UnknownLinuxGnu => "system linker",
        },
    }
}

fn format_bytes_human(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GB", bytes as f64 / GIB)
    } else if bytes >= 1024 * 1024 {
        format!("{:.0} MB", bytes as f64 / MIB)
    } else if bytes >= 1024 {
        format!("{} KB", bytes / 1024)
    } else {
        format!("{bytes} B")
    }
}

// -- Apple CLT Launcher Seam -------------------------------------------------

/// Testable seam for launching macOS `xcode-select --install`.
pub trait CltLauncher: Send + Sync {
    fn launch_install(&self) -> Result<String, String>;
}

/// Live OS implementation of [`CltLauncher`].
pub struct SystemCltLauncher;

impl CltLauncher for SystemCltLauncher {
    fn launch_install(&self) -> Result<String, String> {
        #[cfg(target_os = "macos")]
        {
            let output = Command::new("/usr/bin/xcode-select")
                .arg("--install")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .map_err(|err| format!("Could not run xcode-select --install: {err}"))?;
            let combined = format!(
                "{} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let lower = combined.to_ascii_lowercase();
            if output.status.success() || lower.contains("install requested") {
                Ok(
                    "Opened Apple Command Line Tools installer. Complete the macOS prompt, then select Re-check."
                        .to_owned(),
                )
            } else if lower.contains("already installed") {
                Ok(
                    "Apple Command Line Tools are already installed. Select Re-check to continue."
                        .to_owned(),
                )
            } else {
                Err(format!(
                    "xcode-select --install failed: {}",
                    combined.trim()
                ))
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err("Apple Command Line Tools are only used on macOS.".to_owned())
        }
    }
}

// -- Manifest Parsing & Validation -------------------------------------------

fn is_lowercase_hex(value: &str, expected_len: usize) -> bool {
    value.len() == expected_len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_safe_filename(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 160
        && !name.contains(['/', '\\', ':', '\0'])
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

fn resolve_artifact_url(
    base_url: &str,
    filename: &str,
    explicit_url: Option<&str>,
    download_policy: HttpPolicy<'_>,
) -> Result<String, InstallerError> {
    if !is_safe_filename(filename) {
        return Err(InstallerError::InvalidManifest(format!(
            "unsafe artifact filename {filename:?}"
        )));
    }
    let url = match explicit_url {
        Some(u) if !u.trim().is_empty() => u.trim().to_owned(),
        _ => format!("{}/{filename}", base_url.trim_end_matches('/')),
    };
    validate_url_with_policy(&url, download_policy)?;
    Ok(url)
}

pub fn parse_engine_pack_manifest(
    raw: &[u8],
    expected_revision: &str,
    download_policy: HttpPolicy<'_>,
) -> Result<EnginePackManifest, InstallerError> {
    if raw.len() > MAX_MANIFEST_BYTES {
        return Err(InstallerError::Http(HttpGetError::TooLarge(
            MAX_MANIFEST_BYTES,
        )));
    }
    let manifest: EnginePackManifest = serde_json::from_slice(raw)?;
    if manifest.schema != ENGINE_PACK_MANIFEST_SCHEMA {
        return Err(InstallerError::InvalidManifest(format!(
            "unsupported engine pack manifest schema {:?}",
            manifest.schema
        )));
    }
    if !is_lowercase_hex(&manifest.revision, 40) {
        return Err(InstallerError::InvalidManifest(format!(
            "engine manifest revision {:?} must be a 40-char lowercase git SHA",
            manifest.revision
        )));
    }
    if manifest.revision != expected_revision {
        return Err(InstallerError::InvalidManifest(format!(
            "engine manifest revision {} does not match running build {}",
            manifest.revision, expected_revision
        )));
    }
    if manifest.rustc_version != PINNED_RUSTC_VERSION {
        return Err(InstallerError::InvalidManifest(format!(
            "engine manifest rustc_version {:?} does not match pinned {PINNED_RUSTC_VERSION}",
            manifest.rustc_version
        )));
    }
    if manifest.engine_manifest_schema != ENGINE_MANIFEST_SCHEMA_V2 {
        return Err(InstallerError::InvalidManifest(format!(
            "engine manifest engine_manifest_schema {:?} does not match {ENGINE_MANIFEST_SCHEMA_V2}",
            manifest.engine_manifest_schema
        )));
    }

    let expected_subdir = format!("aot-engine/{expected_revision}");
    for (key, art) in &manifest.artifacts {
        if art.pack_id != *key {
            return Err(InstallerError::InvalidManifest(format!(
                "artifact key {key:?} mismatches pack_id {:?}",
                art.pack_id
            )));
        }
        if !is_safe_filename(&art.filename) || !art.filename.ends_with(".tar.zst") {
            return Err(InstallerError::InvalidManifest(format!(
                "invalid Layer 1 filename {:?}",
                art.filename
            )));
        }
        if !is_lowercase_hex(&art.sha256, 64) {
            return Err(InstallerError::InvalidManifest(format!(
                "invalid Layer 1 sha256 for {key}"
            )));
        }
        if art.size_bytes == 0 || art.size_bytes > MAX_PACK_DOWNLOAD_BYTES {
            return Err(InstallerError::InvalidManifest(format!(
                "Layer 1 size_bytes {} out of bounds for {key}",
                art.size_bytes
            )));
        }
        if art.uncompressed_bytes == 0 || art.uncompressed_bytes > MAX_PACK_UNCOMPRESSED_BYTES {
            return Err(InstallerError::InvalidManifest(format!(
                "Layer 1 uncompressed_bytes {} out of bounds for {key}",
                art.uncompressed_bytes
            )));
        }
        if art.file_count == 0 || art.file_count > MAX_PACK_FILE_COUNT {
            return Err(InstallerError::InvalidManifest(format!(
                "Layer 1 file_count {} out of bounds for {key}",
                art.file_count
            )));
        }
        if art.extract_subdir != expected_subdir {
            return Err(InstallerError::InvalidManifest(format!(
                "Layer 1 extract_subdir {:?} must equal {:?}",
                art.extract_subdir, expected_subdir
            )));
        }
        if art.engine_manifest_schema != ENGINE_MANIFEST_SCHEMA_V2 {
            return Err(InstallerError::InvalidManifest(format!(
                "Layer 1 artifact {key} engine_manifest_schema mismatch"
            )));
        }
        if art.rustc_version != PINNED_RUSTC_VERSION {
            return Err(InstallerError::InvalidManifest(format!(
                "Layer 1 artifact {key} rustc_version mismatch"
            )));
        }
        if let Some(url) = art.url.as_deref() {
            validate_url_with_policy(url, download_policy)?;
        }
    }
    Ok(manifest)
}

pub fn parse_toolchain_pack_manifest(
    raw: &[u8],
    download_policy: HttpPolicy<'_>,
) -> Result<ToolchainPackManifest, InstallerError> {
    if raw.len() > MAX_MANIFEST_BYTES {
        return Err(InstallerError::Http(HttpGetError::TooLarge(
            MAX_MANIFEST_BYTES,
        )));
    }
    let manifest: ToolchainPackManifest = serde_json::from_slice(raw)?;
    if manifest.schema != TOOLCHAIN_PACK_MANIFEST_SCHEMA {
        return Err(InstallerError::InvalidManifest(format!(
            "unsupported toolchain pack manifest schema {:?}",
            manifest.schema
        )));
    }
    if manifest.rustc_version != PINNED_RUSTC_VERSION {
        return Err(InstallerError::InvalidManifest(format!(
            "toolchain manifest rustc_version {:?} does not match pinned {PINNED_RUSTC_VERSION}",
            manifest.rustc_version
        )));
    }

    for (key, art) in &manifest.artifacts {
        if art.pack_id != *key {
            return Err(InstallerError::InvalidManifest(format!(
                "toolchain artifact key {key:?} mismatches pack_id {:?}",
                art.pack_id
            )));
        }
        if !is_safe_filename(&art.filename) || !art.filename.ends_with(".tar.zst") {
            return Err(InstallerError::InvalidManifest(format!(
                "invalid Layer 2 filename {:?}",
                art.filename
            )));
        }
        if !is_lowercase_hex(&art.sha256, 64) {
            return Err(InstallerError::InvalidManifest(format!(
                "invalid Layer 2 sha256 for {key}"
            )));
        }
        if art.size_bytes == 0 || art.size_bytes > MAX_PACK_DOWNLOAD_BYTES {
            return Err(InstallerError::InvalidManifest(format!(
                "Layer 2 size_bytes {} out of bounds for {key}",
                art.size_bytes
            )));
        }
        if art.uncompressed_bytes == 0 || art.uncompressed_bytes > MAX_PACK_UNCOMPRESSED_BYTES {
            return Err(InstallerError::InvalidManifest(format!(
                "Layer 2 uncompressed_bytes {} out of bounds for {key}",
                art.uncompressed_bytes
            )));
        }
        if art.file_count == 0 || art.file_count > MAX_PACK_FILE_COUNT {
            return Err(InstallerError::InvalidManifest(format!(
                "Layer 2 file_count {} out of bounds for {key}",
                art.file_count
            )));
        }
        let expected_subdir = format!(
            "toolchains/{}",
            cached_toolchain_dir_name(&art.target_triple)
        );
        if art.extract_subdir != expected_subdir {
            return Err(InstallerError::InvalidManifest(format!(
                "Layer 2 extract_subdir {:?} must equal {:?}",
                art.extract_subdir, expected_subdir
            )));
        }
        // Validate rustc_relpath strictly against traversal / drive letters / colons.
        resolve_engine_relative_path(Path::new("."), "rustc_relpath", &art.rustc_relpath)
            .map_err(InstallerError::InvalidManifest)?;
        if let Some(url) = art.url.as_deref() {
            validate_url_with_policy(url, download_policy)?;
        }
    }
    Ok(manifest)
}

// -- Lock-Coordinated Staging Sweep & Post-Activation Revision Pruning -------

fn staging_lock_path(staging_root: &Path, dir_name: &str) -> PathBuf {
    staging_root.join(format!("{dir_name}.lock"))
}

struct ActiveStagingDir {
    dir: Option<tempfile::TempDir>,
    lock_path: PathBuf,
    _lock: File,
}

impl ActiveStagingDir {
    fn create(staging_root: &Path) -> io::Result<Self> {
        fs::create_dir_all(staging_root)?;
        let dir = tempfile::Builder::new()
            .prefix(STAGING_DIR_PREFIX)
            .tempdir_in(staging_root)?;
        let dir_name = dir
            .path()
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| io::Error::other("non-UTF8 staging directory name"))?;
        let lock_path = staging_lock_path(staging_root, dir_name);
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        lock.try_lock().map_err(|err| match err {
            TryLockError::WouldBlock => io::Error::new(
                io::ErrorKind::WouldBlock,
                "staging directory lock already held",
            ),
            TryLockError::Error(io_err) => io_err,
        })?;
        Ok(Self {
            dir: Some(dir),
            lock_path,
            _lock: lock,
        })
    }

    fn path(&self) -> &Path {
        self.dir.as_ref().expect("staging dir active").path()
    }
}

impl Drop for ActiveStagingDir {
    fn drop(&mut self) {
        // Drop and remove the staging directory while the sibling lockfile is
        // still exclusively held, then remove the lockfile best-effort.
        drop(self.dir.take());
        let _ = fs::remove_file(&self.lock_path);
    }
}

fn acquire_publish_lock(staging_root: &Path) -> io::Result<File> {
    fs::create_dir_all(staging_root)?;
    let lock_path = staging_root.join(INSTALLER_PUBLISH_LOCK);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)?;
    file.lock()?;
    Ok(file)
}

/// Remove orphaned `<data_dir>/.staging/aot-install-*` directories older than
/// `STALE_STAGING_AGE` without racing active or suspended installs (skips any
/// staging dir whose sibling advisory lock is held) or following symlinks.
pub fn sweep_stale_staging_dirs(data_dir: &Path) -> usize {
    sweep_stale_staging_dirs_older_than(data_dir, STALE_STAGING_AGE, SystemTime::now())
}

pub fn sweep_stale_staging_dirs_older_than(
    data_dir: &Path,
    max_age: Duration,
    now: SystemTime,
) -> usize {
    let staging_root = data_dir.join(STAGING_ROOT_DIR);
    let Ok(entries) = fs::read_dir(&staging_root) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with(STAGING_DIR_PREFIX) || name_str.ends_with(".lock") {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        let is_stale = now
            .duration_since(modified)
            .is_ok_and(|age| age >= max_age);
        if !is_stale {
            continue;
        }
        let lock_path = staging_lock_path(&staging_root, name_str);
        let Ok(lock_file) = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
        else {
            continue;
        };
        if lock_file.try_lock().is_err() {
            // Active or suspended installer still holds this staging lock.
            continue;
        }
        if fs::remove_dir_all(&path).is_ok() {
            removed += 1;
            drop(lock_file);
            let _ = fs::remove_file(&lock_path);
        }
    }
    removed
}

/// Prune old `<data_dir>/aot-engine/<old-rev>` directories AFTER activating
/// `active_revision`. Strictly restricted to valid 40-char lowercase hex
/// revision directories whose peer shared use-lock is not held. Never deletes
/// `active_revision`, non-revision folders, symlinks, or Layer 2 toolchains.
pub fn prune_stale_engine_revisions(data_dir: &Path, active_revision: &str) -> Vec<String> {
    let engine_root = data_dir.join("aot-engine");
    let Ok(entries) = fs::read_dir(&engine_root) else {
        return Vec::new();
    };
    let mut pruned = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str == active_revision || !is_lowercase_hex(name_str, 40) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let use_lock_path = super::engine_revision_use_lock_path(&engine_root, name_str);
        let Ok(lock_file) = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&use_lock_path)
        else {
            continue;
        };
        if lock_file.try_lock().is_err() {
            // Another running fn64 process holds a shared use-lock on this revision.
            continue;
        }
        if fs::remove_dir_all(&path).is_ok() {
            pruned.push(name_str.to_owned());
            drop(lock_file);
            let _ = fs::remove_file(&use_lock_path);
        }
    }
    pruned.sort();
    pruned
}

// -- Core Installer Execution ------------------------------------------------

/// Configuration for running the layered installer (production uses strict
/// pinned-host HTTPS-only zero-redirect policies; tests inject loopback).
pub struct InstallerConfig<'a> {
    pub base_url: String,
    pub manifest_policy: HttpPolicy<'a>,
    pub download_policy: HttpPolicy<'a>,
    pub manifest_timeout: Duration,
    pub download_timeout: Duration,
    pub disk_safety_margin_bytes: u64,
}

impl Default for InstallerConfig<'static> {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_PACK_BASE_URL.to_owned(),
            manifest_policy: production_manifest_policy(),
            download_policy: production_pack_download_policy(),
            manifest_timeout: MANIFEST_TIMEOUT,
            download_timeout: PACK_DOWNLOAD_TIMEOUT,
            disk_safety_margin_bytes: DISK_SPACE_SAFETY_MARGIN_BYTES,
        }
    }
}

/// Run the detect-first layered installer in production using `SystemProbe`
/// and real disk-space probing. Never called at startup; invoke ONLY on
/// explicit user action.
pub fn install_native_speed<F>(
    plan: &NativeSetupPlan,
    data_dir: &Path,
    expected_revision: Option<&str>,
    cancel: Arc<AtomicBool>,
    on_progress: F,
) -> Result<InstallOutcome, InstallerError>
where
    F: FnMut(InstallProgress) + Send + 'static,
{
    install_native_speed_with(
        plan,
        data_dir,
        expected_revision,
        &InstallerConfig::default(),
        &SystemProbe,
        free_space,
        cancel,
        on_progress,
    )
}

/// Fully testable installer entry point with injectable HTTP config,
/// `EnvProbe` (for verifying extracted `engine.json` v2 and `rustc 1.100.0`),
/// and `free_space_fn` (for deterministic disk-space failure testing).
#[allow(clippy::too_many_arguments)]
pub fn install_native_speed_with<F>(
    plan: &NativeSetupPlan,
    data_dir: &Path,
    expected_revision: Option<&str>,
    config: &InstallerConfig<'_>,
    probe: &dyn EnvProbe,
    free_space_fn: fn(&Path) -> io::Result<u64>,
    cancel: Arc<AtomicBool>,
    on_progress: F,
) -> Result<InstallOutcome, InstallerError>
where
    F: FnMut(InstallProgress) + Send + 'static,
{
    install_native_speed_inner(
        plan,
        data_dir,
        expected_revision,
        config,
        probe,
        free_space_fn,
        cancel,
        None,
        on_progress,
    )
}

#[allow(clippy::too_many_arguments)]
fn install_native_speed_inner<F>(
    plan: &NativeSetupPlan,
    data_dir: &Path,
    expected_revision: Option<&str>,
    config: &InstallerConfig<'_>,
    probe: &dyn EnvProbe,
    free_space_fn: fn(&Path) -> io::Result<u64>,
    cancel: Arc<AtomicBool>,
    before_commit_hook: Option<&dyn Fn()>,
    on_progress: F,
) -> Result<InstallOutcome, InstallerError>
where
    F: FnMut(InstallProgress) + Send + 'static,
{
    if cancel.load(Ordering::Acquire) {
        return Err(InstallerError::Cancelled);
    }

    let action = plan_install_delta(plan, expected_revision);
    let (need_layer1, need_layer2, pack_id, revision, target_triple) = match action {
        InstallAction::AlreadyReady => {
            return Ok(InstallOutcome {
                downloaded_layer1: false,
                downloaded_layer2: false,
                installed_revision: expected_revision.map(str::to_owned),
                engine_dir: plan
                    .detected_tools
                    .layer1_engine
                    .as_ref()
                    .map(|e| e.engine_dir.clone()),
                toolchain_dir: None,
            });
        }
        InstallAction::InstallAppleClt => {
            return Err(InstallerError::NotAutoInstallable(
                "Install Apple Command Line Tools first, then select Re-check.".to_owned(),
            ));
        }
        InstallAction::ManualRequired { reason, .. } => {
            return Err(InstallerError::NotAutoInstallable(reason));
        }
        InstallAction::DownloadLayers {
            need_layer1,
            need_layer2,
            pack_id,
            revision,
            target_triple,
            ..
        } => (need_layer1, need_layer2, pack_id, revision, target_triple),
    };

    fs::create_dir_all(data_dir)?;
    let _ = sweep_stale_staging_dirs(data_dir);

    let expected_abi_lane = plan.abi_lane.as_str();
    let step_count = u8::from(need_layer1) + u8::from(need_layer2);
    let progress = Arc::new(Mutex::new(on_progress));
    let emit = |phase: InstallPhase, received: u64, total: u64, step_idx: u8| {
        if let Ok(mut cb) = progress.lock() {
            cb(InstallProgress {
                phase,
                received_bytes: received,
                total_bytes: total,
                step_index: step_idx,
                step_count,
            });
        }
    };

    emit(InstallPhase::CheckingManifest, 0, 0, 1);

    // 1. Fetch ONLY the manifests required by the minimal delta.
    let base = config.base_url.trim_end_matches('/');
    let layer2_spec = if need_layer2 {
        let url = format!("{base}/toolchain-{PINNED_RUSTC_VERSION}-manifest.json");
        let raw = https_get_with_policy(
            &url,
            MAX_MANIFEST_BYTES,
            config.manifest_timeout,
            config.manifest_policy,
            Arc::clone(&cancel),
        )
        .map_err(map_http_err)?;
        let manifest = parse_toolchain_pack_manifest(&raw, config.download_policy)?;
        let artifact = manifest
            .artifacts
            .get(pack_id)
            .cloned()
            .ok_or_else(|| InstallerError::MissingArtifact {
                pack_id: pack_id.to_owned(),
            })?;
        if artifact.abi_lane != expected_abi_lane {
            return Err(InstallerError::InvalidManifest(format!(
                "Layer 2 artifact abi_lane {:?} does not match host {:?}",
                artifact.abi_lane, expected_abi_lane
            )));
        }
        if artifact.target_triple != target_triple {
            return Err(InstallerError::InvalidManifest(format!(
                "Layer 2 artifact target_triple {:?} does not match host {:?}",
                artifact.target_triple, target_triple
            )));
        }
        let download_url = resolve_artifact_url(
            base,
            &artifact.filename,
            artifact.url.as_deref(),
            config.download_policy,
        )?;
        Some((artifact, download_url))
    } else {
        None
    };

    let layer1_spec = if need_layer1 {
        let url = format!("{base}/aot-engine-{revision}-manifest.json");
        let raw = https_get_with_policy(
            &url,
            MAX_MANIFEST_BYTES,
            config.manifest_timeout,
            config.manifest_policy,
            Arc::clone(&cancel),
        )
        .map_err(map_http_err)?;
        let manifest = parse_engine_pack_manifest(&raw, &revision, config.download_policy)?;
        let artifact = manifest
            .artifacts
            .get(pack_id)
            .cloned()
            .ok_or_else(|| InstallerError::MissingArtifact {
                pack_id: pack_id.to_owned(),
            })?;
        if artifact.abi_lane != expected_abi_lane {
            return Err(InstallerError::InvalidManifest(format!(
                "Layer 1 artifact abi_lane {:?} does not match host {:?}",
                artifact.abi_lane, expected_abi_lane
            )));
        }
        if artifact.target_triple != target_triple {
            return Err(InstallerError::InvalidManifest(format!(
                "Layer 1 artifact target_triple {:?} does not match host {:?}",
                artifact.target_triple, target_triple
            )));
        }
        let download_url = resolve_artifact_url(
            base,
            &artifact.filename,
            artifact.url.as_deref(),
            config.download_policy,
        )?;
        Some((artifact, download_url))
    } else {
        None
    };

    // 2. Pre-flight disk space check BEFORE downloading any pack archive.
    let mut required_bytes = config.disk_safety_margin_bytes;
    if let Some((ref art, _)) = layer2_spec {
        required_bytes = required_bytes
            .saturating_add(art.size_bytes)
            .saturating_add(art.uncompressed_bytes);
    }
    if let Some((ref art, _)) = layer1_spec {
        required_bytes = required_bytes
            .saturating_add(art.size_bytes)
            .saturating_add(art.uncompressed_bytes);
    }
    let available = free_space_fn(data_dir)?;
    if available < required_bytes {
        return Err(InstallerError::InsufficientDiskSpace {
            available,
            required: required_bytes,
        });
    }

    // 3. Create lock-protected isolated staging directory under `<data_dir>/.staging/`.
    let staging_root = data_dir.join(STAGING_ROOT_DIR);
    let staging_dir = ActiveStagingDir::create(&staging_root)?;

    let mut current_step = 0u8;
    let mut installed_toolchain_dir = None;
    let mut installed_engine_dir = None;

    // 4. Install Layer 2 first (if needed) so Layer 1 verification finds it immediately.
    if let Some((artifact, download_url)) = layer2_spec {
        current_step += 1;
        let expected_subdir = format!(
            "toolchains/{}",
            cached_toolchain_dir_name(&artifact.target_triple)
        );
        if artifact.extract_subdir != expected_subdir {
            return Err(InstallerError::InvalidManifest(format!(
                "Layer 2 extract_subdir {:?} does not match {:?}",
                artifact.extract_subdir, expected_subdir
            )));
        }
        let archive_path = staging_dir.path().join("layer2.tar.zst");
        let extract_root = staging_dir.path().join("layer2-extract");

        download_and_verify_pack(
            &download_url,
            &artifact.filename,
            artifact.size_bytes,
            &artifact.sha256,
            &archive_path,
            config.download_policy,
            config.download_timeout,
            Arc::clone(&cancel),
            {
                let progress = Arc::clone(&progress);
                let step = current_step;
                move |received, total| {
                    if let Ok(mut cb) = progress.lock() {
                        cb(InstallProgress {
                            phase: InstallPhase::DownloadingToolchain,
                            received_bytes: received,
                            total_bytes: total,
                            step_index: step,
                            step_count,
                        });
                    }
                }
            },
        )?;

        emit(InstallPhase::VerifyingToolchain, 0, 0, current_step);
        let archive_file = File::open(&archive_path)?;
        let stats = extract_tar_zst_safely_with_prefix(
            BufReader::new(archive_file),
            &extract_root,
            Some(&expected_subdir),
            artifact.uncompressed_bytes,
            artifact.file_count,
            &cancel,
        )?;
        let _ = fs::remove_file(&archive_path);
        if stats.files_extracted == 0 {
            return Err(InstallerError::VerificationFailed(
                "Layer 2 archive extracted zero files".to_owned(),
            ));
        }

        let staged_subtree = resolve_engine_relative_path(
            &extract_root,
            "extract_subdir",
            &expected_subdir,
        )
        .map_err(InstallerError::VerificationFailed)?;
        if !staged_subtree.is_dir() {
            return Err(InstallerError::VerificationFailed(format!(
                "Layer 2 archive missing expected extract_subdir {expected_subdir:?}"
            )));
        }
        verify_staged_layer2(&staged_subtree, &artifact, probe)?;

        // Close cancellation-vs-commit race: check `cancel` under the
        // installer publication lock immediately before atomic rename.
        if let Some(hook) = before_commit_hook {
            hook();
        }
        let _publish_lock = acquire_publish_lock(&staging_root)?;
        if cancel.load(Ordering::Acquire) {
            return Err(InstallerError::Cancelled);
        }

        emit(InstallPhase::InstallingToolchain, 0, 0, current_step);
        let final_dir = data_dir
            .join("toolchains")
            .join(cached_toolchain_dir_name(&artifact.target_triple));
        atomic_replace_dir(&staged_subtree, &final_dir)?;
        installed_toolchain_dir = Some(final_dir);
    }

    // 5. Install Layer 1 (if needed).
    if let Some((artifact, download_url)) = layer1_spec {
        current_step += 1;
        let expected_subdir = format!("aot-engine/{revision}");
        if artifact.extract_subdir != expected_subdir {
            return Err(InstallerError::InvalidManifest(format!(
                "Layer 1 extract_subdir {:?} does not match {:?}",
                artifact.extract_subdir, expected_subdir
            )));
        }
        let archive_path = staging_dir.path().join("layer1.tar.zst");
        let extract_root = staging_dir.path().join("layer1-extract");

        download_and_verify_pack(
            &download_url,
            &artifact.filename,
            artifact.size_bytes,
            &artifact.sha256,
            &archive_path,
            config.download_policy,
            config.download_timeout,
            Arc::clone(&cancel),
            {
                let progress = Arc::clone(&progress);
                let step = current_step;
                move |received, total| {
                    if let Ok(mut cb) = progress.lock() {
                        cb(InstallProgress {
                            phase: InstallPhase::DownloadingEngine,
                            received_bytes: received,
                            total_bytes: total,
                            step_index: step,
                            step_count,
                        });
                    }
                }
            },
        )?;

        emit(InstallPhase::VerifyingEngine, 0, 0, current_step);
        let archive_file = File::open(&archive_path)?;
        let stats = extract_tar_zst_safely_with_prefix(
            BufReader::new(archive_file),
            &extract_root,
            Some(&expected_subdir),
            artifact.uncompressed_bytes,
            artifact.file_count,
            &cancel,
        )?;
        let _ = fs::remove_file(&archive_path);
        if stats.files_extracted == 0 {
            return Err(InstallerError::VerificationFailed(
                "Layer 1 archive extracted zero files".to_owned(),
            ));
        }

        let staged_subtree = resolve_engine_relative_path(
            &extract_root,
            "extract_subdir",
            &expected_subdir,
        )
        .map_err(InstallerError::VerificationFailed)?;
        if !staged_subtree.is_dir() {
            return Err(InstallerError::VerificationFailed(format!(
                "Layer 1 archive missing expected extract_subdir {expected_subdir:?}"
            )));
        }

        // Verify strict `engine.json` v2 (rejecting legacy schema-less v1) and
        // exact `rustc 1.100.0` BEFORE moving to final destination.
        ResolvedEngineManifest::load_strict_v2_with_probe_and_data_dir(
            &staged_subtree,
            &revision,
            Some(data_dir),
            probe,
        )
        .map_err(InstallerError::VerificationFailed)?;

        // Close cancellation-vs-commit race: check `cancel` under the
        // installer publication lock immediately before atomic rename.
        if let Some(hook) = before_commit_hook {
            hook();
        }
        let _publish_lock = acquire_publish_lock(&staging_root)?;
        if cancel.load(Ordering::Acquire) {
            return Err(InstallerError::Cancelled);
        }

        emit(InstallPhase::InstallingEngine, 0, 0, current_step);
        let final_dir = data_dir.join("aot-engine").join(&revision);
        atomic_replace_dir(&staged_subtree, &final_dir)?;
        installed_engine_dir = Some(final_dir);
    }

    emit(InstallPhase::Activating, 0, 0, step_count.max(1));
    // `staging_dir` drops here, deleting staging contents and releasing its lock.
    drop(staging_dir);

    Ok(InstallOutcome {
        downloaded_layer1: need_layer1,
        downloaded_layer2: need_layer2,
        installed_revision: Some(revision),
        engine_dir: installed_engine_dir,
        toolchain_dir: installed_toolchain_dir,
    })
}

fn map_http_err(err: HttpGetError) -> InstallerError {
    match err {
        HttpGetError::Cancelled => InstallerError::Cancelled,
        other => InstallerError::Http(other),
    }
}

struct PackStreamSink<F> {
    file: Option<File>,
    closed: bool,
    hasher: Sha256,
    received: u64,
    expected_bytes: u64,
    on_progress: F,
}

impl<F: FnMut(u64, u64)> PackStreamSink<F> {
    fn new(file: File, expected_bytes: u64, on_progress: F) -> Self {
        Self {
            file: Some(file),
            closed: false,
            hasher: Sha256::new(),
            received: 0,
            expected_bytes,
            on_progress,
        }
    }

    fn write_chunk(&mut self, chunk: &[u8]) -> io::Result<()> {
        if self.closed {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "pack stream sink closed",
            ));
        }
        let next = self.received.saturating_add(chunk.len() as u64);
        if next > self.expected_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "pack stream exceeded declared size_bytes",
            ));
        }
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("pack staging file closed"))?;
        file.write_all(chunk)?;
        self.hasher.update(chunk);
        self.received = next;
        (self.on_progress)(self.received, self.expected_bytes);
        Ok(())
    }

    fn close_for_abort(&mut self) {
        self.closed = true;
        drop(self.file.take());
    }

    fn finish(&mut self) -> io::Result<(u64, String)> {
        self.closed = true;
        if let Some(mut file) = self.file.take() {
            file.flush()?;
        }
        let digest = fn64_net::hex(&self.hasher.clone().finalize());
        Ok((self.received, digest))
    }
}

#[allow(clippy::too_many_arguments)]
fn download_and_verify_pack<F>(
    url: &str,
    filename: &str,
    expected_bytes: u64,
    expected_sha256: &str,
    dest_path: &Path,
    policy: HttpPolicy<'_>,
    timeout: Duration,
    cancel: Arc<AtomicBool>,
    on_progress: F,
) -> Result<(), InstallerError>
where
    F: FnMut(u64, u64) + Send + 'static,
{
    if cancel.load(Ordering::Relaxed) {
        return Err(InstallerError::Cancelled);
    }
    validate_url_with_policy(url, policy)?;
    let max_bytes = usize::try_from(expected_bytes)
        .map_err(|_| InstallerError::InvalidManifest("size_bytes overflows usize".to_owned()))?;
    let file = File::create(dest_path)?;
    let sink = Arc::new(Mutex::new(PackStreamSink::new(
        file,
        expected_bytes,
        on_progress,
    )));
    let sink_cb = Arc::clone(&sink);
    let stream_res = https_get_stream_with_policy(
        url,
        max_bytes,
        timeout,
        policy,
        Arc::clone(&cancel),
        move |chunk, _| {
            let mut guard = sink_cb.lock().unwrap_or_else(|e| e.into_inner());
            guard.write_chunk(chunk)
        },
    );
    match stream_res {
        Ok(_) => {}
        Err(err) => {
            if let Ok(mut guard) = sink.lock() {
                guard.close_for_abort();
            }
            let _ = fs::remove_file(dest_path);
            return Err(map_http_err(err));
        }
    }

    let (received, actual_sha256) = {
        let mut guard = sink.lock().unwrap_or_else(|e| e.into_inner());
        guard.finish()?
    };
    if cancel.load(Ordering::Relaxed) {
        let _ = fs::remove_file(dest_path);
        return Err(InstallerError::Cancelled);
    }
    if received != expected_bytes {
        let _ = fs::remove_file(dest_path);
        return Err(InstallerError::SizeMismatch {
            expected: expected_bytes,
            actual: received,
        });
    }
    if actual_sha256 != expected_sha256 {
        let _ = fs::remove_file(dest_path);
        return Err(InstallerError::DigestMismatch {
            filename: filename.to_owned(),
            expected: expected_sha256.to_owned(),
            actual: actual_sha256,
        });
    }
    Ok(())
}

fn verify_staged_layer2(
    extract_dir: &Path,
    artifact: &ToolchainPackArtifact,
    probe: &dyn EnvProbe,
) -> Result<(), InstallerError> {
    let rustc_path = resolve_engine_relative_path(
        extract_dir,
        "rustc_relpath",
        &artifact.rustc_relpath,
    )
    .map_err(InstallerError::VerificationFailed)?;

    let canonical_root = fs::canonicalize(extract_dir).map_err(|e| {
        InstallerError::VerificationFailed(format!("cannot canonicalize staged toolchain: {e}"))
    })?;
    let canonical_rustc = fs::canonicalize(&rustc_path).map_err(|_| {
        InstallerError::VerificationFailed(format!(
            "staged toolchain missing rustc at {}",
            artifact.rustc_relpath
        ))
    })?;
    if !canonical_rustc.starts_with(&canonical_root) || !canonical_rustc.is_file() {
        return Err(InstallerError::VerificationFailed(format!(
            "staged rustc {} is invalid or escapes toolchain dir",
            artifact.rustc_relpath
        )));
    }
    let bin_dir = rustc_path.parent().ok_or_else(|| {
        InstallerError::VerificationFailed("rustc_relpath has no parent bin directory".to_owned())
    })?;
    verify_exact_rustc_in_bin(bin_dir, probe).map_err(InstallerError::VerificationFailed)?;

    let lld_candidates = [
        extract_dir
            .join("lib")
            .join("rustlib")
            .join(&artifact.target_triple)
            .join("bin")
            .join("rust-lld.exe"),
        extract_dir.join("bin").join("rust-lld.exe"),
        extract_dir.join("bin").join("lld.exe"),
        extract_dir
            .join("lib")
            .join("rustlib")
            .join(&artifact.target_triple)
            .join("bin")
            .join("gcc-ld")
            .join("ld.lld.exe"),
    ];

    if artifact.abi_lane == AbiLane::WindowsGnullvm.as_str() {
        if !artifact.bundles_linker {
            return Err(InstallerError::VerificationFailed(
                "windows-gnullvm Layer 2 pack must declare bundles_linker=true".to_owned(),
            ));
        }
        let rustc_exe = extract_dir.join("bin").join("rustc.exe");
        if !rustc_exe.is_file() {
            return Err(InstallerError::VerificationFailed(
                "windows-gnullvm Layer 2 pack missing bin/rustc.exe".to_owned(),
            ));
        }
        if !lld_candidates.iter().any(|p| p.is_file()) {
            return Err(InstallerError::VerificationFailed(format!(
                "windows-gnullvm Layer 2 pack missing bundled lld executable (checked lib/rustlib/{}/bin/rust-lld.exe, bin/rust-lld.exe, bin/lld.exe, lib/rustlib/{}/bin/gcc-ld/ld.lld.exe)",
                artifact.target_triple, artifact.target_triple
            )));
        }
        let self_contained_dir = extract_dir
            .join("lib")
            .join("rustlib")
            .join(&artifact.target_triple)
            .join("lib")
            .join("self-contained");
        let crt2 = self_contained_dir.join("crt2.o");
        if !crt2.is_file() {
            return Err(InstallerError::VerificationFailed(format!(
                "windows-gnullvm Layer 2 pack missing lib/rustlib/{}/lib/self-contained/crt2.o",
                artifact.target_triple
            )));
        }
        let missing_stubs: Vec<&str> = WINDOWS_GNULLVM_REQUIRED_WIN32_STUBS
            .iter()
            .copied()
            .filter(|stub| !self_contained_dir.join(stub).is_file())
            .collect();
        if !missing_stubs.is_empty() {
            return Err(InstallerError::VerificationFailed(format!(
                "windows-gnullvm Layer 2 pack missing {} required Win32 import stub(s) under lib/rustlib/{}/lib/self-contained/ (e.g. {})",
                missing_stubs.len(),
                artifact.target_triple,
                missing_stubs[0]
            )));
        }
    } else if artifact.bundles_linker && !lld_candidates.iter().any(|p| p.is_file()) {
        return Err(InstallerError::VerificationFailed(
            "bundled linker flag set on Layer 2 pack, but lld executable is missing".to_owned(),
        ));
    }
    Ok(())
}

static BACKUP_DIR_NONCE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

/// Allocate a unique sibling backup directory beside `dest_dir` (OUTSIDE
/// `.staging/` so `ActiveStagingDir::drop` never deletes a preserved backup
/// if commit + rollback both fail under a persistent Windows Defender lock).
fn sibling_backup_dir_path(dest_dir: &Path) -> io::Result<PathBuf> {
    let parent = dest_dir.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("destination {} has no parent directory", dest_dir.display()),
        )
    })?;
    let name = dest_dir
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "destination {} has no UTF-8 directory name",
                    dest_dir.display()
                ),
            )
        })?;
    let pid = std::process::id();
    for _ in 0..1024 {
        let nonce = BACKUP_DIR_NONCE.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{name}.backup.{pid}.{nonce}"));
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "could not allocate unique backup directory beside {}",
            dest_dir.display()
        ),
    ))
}

/// Atomically replace `dest_dir` with `staged_dir` (same filesystem under
/// `data_dir`). If `dest_dir` already exists, swap it to a sibling backup
/// directory beside `dest_dir` (outside `.staging/`) first and restore it if
/// the move fails. On Windows, retries transient Defender real-time scanner
/// locks (`ERROR_ACCESS_DENIED` / `ERROR_SHARING_VIOLATION`) with bounded
/// exponential backoff. If both commit and rollback fail, preserves the
/// sibling backup on disk and surfaces both errors plus the backup path.
fn atomic_replace_dir(staged_dir: &Path, dest_dir: &Path) -> Result<(), InstallerError> {
    atomic_replace_dir_with(staged_dir, dest_dir, super::rename_with_windows_retry)
}

fn atomic_replace_dir_with<Rename>(
    staged_dir: &Path,
    dest_dir: &Path,
    mut rename_fn: Rename,
) -> Result<(), InstallerError>
where
    Rename: FnMut(&Path, &Path) -> io::Result<()>,
{
    if let Some(parent) = dest_dir.parent() {
        fs::create_dir_all(parent)?;
    }
    let backup = if dest_dir.exists() {
        let b = sibling_backup_dir_path(dest_dir)?;
        rename_fn(dest_dir, &b)?;
        Some(b)
    } else {
        None
    };

    match rename_fn(staged_dir, dest_dir) {
        Ok(()) => {
            if let Some(b) = backup {
                let _ = fs::remove_dir_all(b);
            }
            Ok(())
        }
        Err(commit_err) => {
            if let Some(b) = backup {
                if let Err(restore_err) = rename_fn(&b, dest_dir) {
                    return Err(InstallerError::Io(io::Error::new(
                        commit_err.kind(),
                        format!(
                            "failed to commit {} to {} ({commit_err}); \
                             rollback restore from {} also failed ({restore_err}); \
                             previous backup preserved at {}",
                            staged_dir.display(),
                            dest_dir.display(),
                            b.display(),
                            b.display()
                        ),
                    )));
                }
            }
            Err(InstallerError::Io(commit_err))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aot_manager::setup_plan::test_support::MockProbe;
    use crate::aot_manager::setup_plan::{
        probe_native_setup_with, HostArch, HostOs, ToolchainSource,
    };
    use crate::aot_manager::zstd_tar::test_helpers::{encode_zstd_raw_frame, TarBuilder};
    use crate::aot_manager::{AotManager, BUILDER, ENGINE_MANIFEST, HOST_RECORDS};
    use crate::aot_policy::{BesideGame, Play};
    use crate::profile_paths::ProfilePaths;
    use std::collections::HashMap;
    use std::io::BufRead;
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    const TEST_REV: &str = "0123456789abcdef0123456789abcdef01234567";
    const OLD_REV: &str = "fedcba9876543210fedcba9876543210fedcba98";

    fn host_tuple() -> (
        HostOs,
        HostArch,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
    ) {
        #[cfg(windows)]
        {
            (
                HostOs::Windows,
                HostArch::X86_64,
                "windows-gnullvm",
                "windows-gnullvm",
                "x86_64-pc-windows-gnullvm",
                "bin/rustc.exe",
            )
        }
        #[cfg(target_os = "macos")]
        {
            #[cfg(target_arch = "aarch64")]
            {
                (
                    HostOs::MacOs,
                    HostArch::Aarch64,
                    "macos-arm64",
                    "aarch64-apple-darwin",
                    "aarch64-apple-darwin",
                    "bin/rustc",
                )
            }
            #[cfg(not(target_arch = "aarch64"))]
            {
                (
                    HostOs::MacOs,
                    HostArch::X86_64,
                    "macos-x64",
                    "x86_64-apple-darwin",
                    "x86_64-apple-darwin",
                    "bin/rustc",
                )
            }
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            #[cfg(target_arch = "aarch64")]
            {
                (
                    HostOs::Linux,
                    HostArch::Aarch64,
                    "linux-arm64",
                    "aarch64-unknown-linux-gnu",
                    "aarch64-unknown-linux-gnu",
                    "bin/rustc",
                )
            }
            #[cfg(not(target_arch = "aarch64"))]
            {
                (
                    HostOs::Linux,
                    HostArch::X86_64,
                    "linux-x64",
                    "x86_64-unknown-linux-gnu",
                    "x86_64-unknown-linux-gnu",
                    "bin/rustc",
                )
            }
        }
    }

    /// Seed a complete cached Layer 2 toolchain (including bundled Windows
    /// gnullvm `rust-lld.exe`, `crt2.o`, and all 27 Win32 import stubs from
    /// `WINDOWS_GNULLVM_REQUIRED_WIN32_STUBS`) so Layer-1-only tests always
    /// probe as `SetupStatus::NeedsLayer1` on every OS including Windows.
    fn seed_complete_cached_layer2(data_dir: &Path, os: HostOs, target_triple: &str) {
        let tc_root = data_dir
            .join("toolchains")
            .join(cached_toolchain_dir_name(target_triple));
        let bin_dir = tc_root.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::write(
            bin_dir.join(if os == HostOs::Windows {
                "rustc.exe"
            } else {
                "rustc"
            }),
            b"stub",
        )
        .unwrap();
        if os == HostOs::Windows {
            let lld_dir = tc_root
                .join("lib")
                .join("rustlib")
                .join(target_triple)
                .join("bin");
            let sc_dir = tc_root
                .join("lib")
                .join("rustlib")
                .join(target_triple)
                .join("lib")
                .join("self-contained");
            fs::create_dir_all(&lld_dir).unwrap();
            fs::create_dir_all(&sc_dir).unwrap();
            fs::write(lld_dir.join("rust-lld.exe"), b"lld").unwrap();
            fs::write(sc_dir.join("crt2.o"), b"crt2").unwrap();
            for stub in WINDOWS_GNULLVM_REQUIRED_WIN32_STUBS {
                fs::write(sc_dir.join(stub), b"win32-stub").unwrap();
            }
        }
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        fn64_net::hex(&Sha256::digest(bytes))
    }

    /// Minimal local loopback HTTP/1.1 mock server that records every requested
    /// path and supports optional slow-chunked streaming (for mid-download cancel)
    /// and HTTP redirects (for redirect-rejection tests).
    struct MockServer {
        base_url: String,
        request_count: Arc<AtomicUsize>,
        requested_paths: Arc<Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    enum MockResponse {
        Ok(Vec<u8>),
        SlowChunks {
            chunks: Vec<Vec<u8>>,
            delay: Duration,
            first_chunk_sent: Arc<AtomicBool>,
        },
        Redirect(String),
    }

    impl MockServer {
        fn start(routes: HashMap<String, MockResponse>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let port = listener.local_addr().unwrap().port();
            let base_url = format!("http://127.0.0.1:{port}");
            let request_count = Arc::new(AtomicUsize::new(0));
            let requested_paths = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let routes = Arc::new(routes);

            let rc = Arc::clone(&request_count);
            let rp = Arc::clone(&requested_paths);
            let st = Arc::clone(&stop);
            let handle = std::thread::spawn(move || {
                while !st.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let mut reader = BufReader::new(stream.try_clone().unwrap());
                            let mut req_line = String::new();
                            if reader.read_line(&mut req_line).is_err() || req_line.is_empty() {
                                continue;
                            }
                            let path = req_line
                                .split_whitespace()
                                .nth(1)
                                .unwrap_or("/")
                                .to_owned();
                            // Drain headers
                            loop {
                                let mut hdr = String::new();
                                if reader.read_line(&mut hdr).is_err()
                                    || hdr == "\r\n"
                                    || hdr.is_empty()
                                {
                                    break;
                                }
                            }
                            rc.fetch_add(1, Ordering::SeqCst);
                            rp.lock().unwrap().push(path.clone());

                            match routes.get(&path) {
                                Some(MockResponse::Ok(body)) => {
                                    let header = format!(
                                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                        body.len()
                                    );
                                    let _ = stream.write_all(header.as_bytes());
                                    let _ = stream.write_all(body);
                                    let _ = stream.flush();
                                }
                                Some(MockResponse::SlowChunks {
                                    chunks,
                                    delay,
                                    first_chunk_sent,
                                }) => {
                                    let total: usize = chunks.iter().map(Vec::len).sum();
                                    let header = format!(
                                        "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                                    );
                                    let _ = stream.write_all(header.as_bytes());
                                    for (idx, chunk) in chunks.iter().enumerate() {
                                        if stream.write_all(chunk).is_err() {
                                            break;
                                        }
                                        let _ = stream.flush();
                                        if idx == 0 {
                                            first_chunk_sent.store(true, Ordering::SeqCst);
                                        }
                                        std::thread::sleep(*delay);
                                    }
                                }
                                Some(MockResponse::Redirect(loc)) => {
                                    let resp = format!(
                                        "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                    );
                                    let _ = stream.write_all(resp.as_bytes());
                                    let _ = stream.flush();
                                }
                                None => {
                                    let resp =
                                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                                    let _ = stream.write_all(resp.as_bytes());
                                    let _ = stream.flush();
                                }
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                base_url,
                request_count,
                requested_paths,
                stop,
                handle: Some(handle),
            }
        }

        fn requests(&self) -> usize {
            self.request_count.load(Ordering::SeqCst)
        }

        fn paths(&self) -> Vec<String> {
            self.requested_paths.lock().unwrap().clone()
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    /// Hybrid probe: checks real filesystem for extracted files and reports
    /// `rustc 1.100.0` for any stub `rustc[.exe]` file, with configurable host
    /// OS / arch / linker / pre-existing PATH rustc.
    struct RealFsMockToolProbe {
        os: HostOs,
        arch: HostArch,
        inner: MockProbe,
    }

    impl RealFsMockToolProbe {
        fn new(os: HostOs, arch: HostArch, inner: MockProbe) -> Self {
            Self { os, arch, inner }
        }

        /// Normalize Windows `\` path separators produced by `setup_plan::join_segments`
        /// when simulating `HostOs::Windows` on Unix hosts so real extracted files
        /// are queried seamlessly across every OS.
        fn resolve_real_path(&self, path: &Path) -> PathBuf {
            if self.os == HostOs::Windows && !cfg!(windows) {
                PathBuf::from(path.to_string_lossy().replace('\\', "/"))
            } else {
                path.to_path_buf()
            }
        }
    }

    impl EnvProbe for RealFsMockToolProbe {
        fn host_os(&self) -> HostOs {
            self.os
        }
        fn host_arch(&self) -> HostArch {
            self.arch
        }
        fn env_var(&self, key: &str) -> Option<String> {
            self.inner.env_var(key)
        }
        fn path_dirs(&self) -> Vec<PathBuf> {
            self.inner.path_dirs()
        }
        fn is_file(&self, path: &Path) -> bool {
            self.resolve_real_path(path).is_file() || self.inner.is_file(path)
        }
        fn is_dir(&self, path: &Path) -> bool {
            self.resolve_real_path(path).is_dir() || self.inner.is_dir(path)
        }
        fn read_to_string(&self, path: &Path) -> Option<String> {
            fs::read_to_string(self.resolve_real_path(path))
                .ok()
                .or_else(|| self.inner.read_to_string(path))
        }
        fn read_dir_names(&self, dir: &Path) -> Vec<String> {
            if let Ok(entries) = fs::read_dir(self.resolve_real_path(dir)) {
                let mut names: Vec<String> = entries
                    .flatten()
                    .filter_map(|e| e.file_name().into_string().ok())
                    .collect();
                names.sort();
                return names;
            }
            self.inner.read_dir_names(dir)
        }
        fn run_command(
            &self,
            program: &Path,
            args: &[&str],
        ) -> Option<crate::aot_manager::setup_plan::CommandOutput> {
            if let Some(out) = self.inner.run_command(program, args) {
                return Some(out);
            }
            let real_program = self.resolve_real_path(program);
            let file_name = real_program.file_name()?.to_str()?;
            if matches!(file_name, "rustc" | "rustc.exe")
                && args == ["--version"]
                && real_program.is_file()
            {
                return Some(crate::aot_manager::setup_plan::CommandOutput {
                    success: true,
                    stdout: "rustc 1.100.0 (fn64-test 2026-06-01)\n".to_owned(),
                    stderr: String::new(),
                });
            }
            None
        }
        fn compile_c_probe(
            &self,
            compiler: &Path,
            flags: &[String],
            clang_cl_style: bool,
            source: &str,
        ) -> Option<Vec<u8>> {
            self.inner
                .compile_c_probe(compiler, flags, clang_cl_style, source)
        }
    }

    /// Build a Layer 1 `.tar.zst` matching #1414's real prefixed layout
    /// (`aot-engine/<rev>/...`).
    fn build_layer1_archive_with_discover(revision: &str, discover_bin: &str) -> (Vec<u8>, u64, u64) {
        let prefix = format!("aot-engine/{revision}");
        let manifest_json = serde_json::to_vec(&serde_json::json!({
            "schema": ENGINE_MANIFEST_SCHEMA_V2,
            "revision": revision,
            "discover_bin": discover_bin,
            "shell_jsonl": HOST_RECORDS,
            "rlib_dir": "target/release/deps",
        }))
        .unwrap();
        let discover = b"#!/bin/sh\necho fn64-discover-stub\n";
        let shell_jsonl = b"{\"crate\":\"fn64_shell\"}\n";
        let rlib = b"stub-rlib-bytes";

        let mut tb = TarBuilder::new();
        tb.add_dir("aot-engine", 0o755);
        tb.add_dir(&prefix, 0o755);
        tb.add_dir(&format!("{prefix}/target/release/deps"), 0o755);
        tb.add_file(&format!("{prefix}/{ENGINE_MANIFEST}"), 0o644, &manifest_json);
        tb.add_file(&format!("{prefix}/{discover_bin}"), 0o755, discover);
        tb.add_file(&format!("{prefix}/{HOST_RECORDS}"), 0o644, shell_jsonl);
        tb.add_file(
            &format!("{prefix}/target/release/deps/libfn64_shell.rlib"),
            0o644,
            rlib,
        );
        let tar = tb.finish();
        let zst = encode_zstd_raw_frame(&tar);
        let total_files =
            (manifest_json.len() + discover.len() + shell_jsonl.len() + rlib.len()) as u64;
        (zst, total_files, 4)
    }

    fn build_layer1_archive(revision: &str) -> (Vec<u8>, u64, u64) {
        build_layer1_archive_with_discover(revision, BUILDER)
    }

    /// Build a Layer 2 `.tar.zst` matching #1414's real prefixed layout
    /// (`toolchains/rustc-1.100.0-<target_triple>/...`), including `>100`-char
    /// PAX extended-header paths. When `bundles_linker` is true, populates
    /// `lib/rustlib/<triple>/bin/rust-lld.exe`, `crt2.o`, and every stub in
    /// `win32_stubs` under `lib/rustlib/<triple>/lib/self-contained/`.
    fn build_layer2_archive_with_stubs(
        rustc_relpath: &str,
        target_triple: &str,
        bundles_linker: bool,
        win32_stubs: &[&str],
    ) -> (Vec<u8>, u64, u64) {
        let prefix = format!("toolchains/{}", cached_toolchain_dir_name(target_triple));
        let rustc_stub = b"rustc-1.100.0-stub";
        let long_rlib_stub = b"pax-long-path-stub";

        let mut tb = TarBuilder::new();
        tb.add_dir("toolchains", 0o755);
        tb.add_dir(&prefix, 0o755);
        tb.add_dir(&format!("{prefix}/bin"), 0o755);
        tb.add_file(&format!("{prefix}/{rustc_relpath}"), 0o755, rustc_stub);
        let mut total = rustc_stub.len() as u64;
        let mut count = 1u64;

        if bundles_linker {
            let lld = b"lld-stub";
            let crt = b"crt2-stub";
            tb.add_pax_file(
                &format!("{prefix}/lib/rustlib/{target_triple}/bin/rust-lld.exe"),
                0o755,
                lld,
            );
            tb.add_pax_file(
                &format!("{prefix}/lib/rustlib/{target_triple}/lib/self-contained/crt2.o"),
                0o644,
                crt,
            );
            total += (lld.len() + crt.len()) as u64;
            count += 2;
            for stub in win32_stubs {
                let stub_path = format!(
                    "{prefix}/lib/rustlib/{target_triple}/lib/self-contained/{stub}"
                );
                assert!(
                    stub_path.len() > 100,
                    "Windows gnullvm stub path must exercise >100-char PAX path: {stub_path}"
                );
                tb.add_pax_file(&stub_path, 0o644, long_rlib_stub);
                total += long_rlib_stub.len() as u64;
                count += 1;
            }
        } else {
            let long_pax_path = format!(
                "{prefix}/lib/rustlib/{target_triple}/lib/self-contained/libd3dcompiler_47.a"
            );
            assert!(
                long_pax_path.len() > 100,
                "test fixture must exercise >100-char PAX path: {long_pax_path}"
            );
            tb.add_pax_file(&long_pax_path, 0o644, long_rlib_stub);
            total += long_rlib_stub.len() as u64;
            count += 1;
        }
        let tar = tb.finish();
        (encode_zstd_raw_frame(&tar), total, count)
    }

    fn build_layer2_archive(
        rustc_relpath: &str,
        target_triple: &str,
        bundles_linker: bool,
    ) -> (Vec<u8>, u64, u64) {
        build_layer2_archive_with_stubs(
            rustc_relpath,
            target_triple,
            bundles_linker,
            WINDOWS_GNULLVM_REQUIRED_WIN32_STUBS,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn engine_manifest_json(
        revision: &str,
        pack_id: &str,
        abi_lane: &str,
        target_triple: &str,
        os: &str,
        arch: &str,
        filename: &str,
        archive: &[u8],
        uncompressed_bytes: u64,
        file_count: u64,
    ) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "schema": ENGINE_PACK_MANIFEST_SCHEMA,
            "revision": revision,
            "rustc_version": PINNED_RUSTC_VERSION,
            "engine_manifest_schema": ENGINE_MANIFEST_SCHEMA_V2,
            "artifacts": {
                pack_id: {
                    "pack_id": pack_id,
                    "abi_lane": abi_lane,
                    "target_triple": target_triple,
                    "os": os,
                    "arch": arch,
                    "filename": filename,
                    "sha256": sha256_hex(archive),
                    "size_bytes": archive.len(),
                    "uncompressed_bytes": uncompressed_bytes,
                    "file_count": file_count,
                    "extract_subdir": format!("aot-engine/{revision}"),
                    "engine_manifest_schema": ENGINE_MANIFEST_SCHEMA_V2,
                    "rustc_version": PINNED_RUSTC_VERSION,
                }
            }
        }))
        .unwrap()
    }

    #[allow(clippy::too_many_arguments)]
    fn toolchain_manifest_json(
        pack_id: &str,
        abi_lane: &str,
        target_triple: &str,
        os: &str,
        arch: &str,
        filename: &str,
        rustc_relpath: &str,
        bundles_linker: bool,
        archive: &[u8],
        uncompressed_bytes: u64,
        file_count: u64,
    ) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "schema": TOOLCHAIN_PACK_MANIFEST_SCHEMA,
            "rustc_version": PINNED_RUSTC_VERSION,
            "artifacts": {
                pack_id: {
                    "pack_id": pack_id,
                    "abi_lane": abi_lane,
                    "target_triple": target_triple,
                    "os": os,
                    "arch": arch,
                    "filename": filename,
                    "sha256": sha256_hex(archive),
                    "size_bytes": archive.len(),
                    "uncompressed_bytes": uncompressed_bytes,
                    "file_count": file_count,
                    "extract_subdir": format!("toolchains/{}", cached_toolchain_dir_name(target_triple)),
                    "rustc_relpath": rustc_relpath,
                    "bundles_linker": bundles_linker,
                }
            }
        }))
        .unwrap()
    }

    fn probe_with_host_linker(os: HostOs, arch: HostArch) -> MockProbe {
        match os {
            HostOs::MacOs => MockProbe::new(os, arch)
                .with_file("/usr/bin/xcode-select", "stub")
                .with_cmd(
                    "/usr/bin/xcode-select",
                    &["-p"],
                    true,
                    "/Library/Developer/CommandLineTools\n",
                    "",
                )
                .with_dir("/Library/Developer/CommandLineTools")
                .with_file("/Library/Developer/CommandLineTools/usr/bin/clang", "stub")
                .with_file("/Library/Developer/CommandLineTools/usr/bin/ld", "stub"),
            HostOs::Linux => MockProbe::new(os, arch)
                .with_file("/usr/bin/cc", "stub")
                .with_file("/usr/bin/ld", "stub")
                .with_file("/usr/include/alsa/asoundlib.h", "stub")
                .with_file("/usr/lib/libX11.so", "stub")
                .with_file("/usr/lib/libvulkan.so", "stub"),
            HostOs::Windows => MockProbe::new(os, arch),
        }
    }

    fn test_config(base_url: &str) -> InstallerConfig<'static> {
        InstallerConfig {
            base_url: base_url.to_owned(),
            manifest_policy: test_loopback_policy(),
            download_policy: test_loopback_policy(),
            manifest_timeout: Duration::from_secs(5),
            download_timeout: Duration::from_secs(10),
            disk_safety_margin_bytes: 1024,
        }
    }

    // 1. Detect-first minimal delta (Layer 1 only vs Layer 1 + Layer 2) + 8. Zero startup network calls.
    #[test]
    fn installer_detect_first_minimal_delta_and_zero_startup_network_calls() {
        let (os, arch, pack_id, abi_lane, target_triple, rustc_relpath) = host_tuple();
        let bundles_linker = os == HostOs::Windows;
        let (l1_archive, l1_uncomp, l1_files) = build_layer1_archive(TEST_REV);
        let (l2_archive, l2_uncomp, l2_files) =
            build_layer2_archive(rustc_relpath, target_triple, bundles_linker);

        let l1_file = format!("aot-engine-{TEST_REV}-{pack_id}.tar.zst");
        let l2_file = format!("toolchain-{PINNED_RUSTC_VERSION}-{pack_id}.tar.zst");

        let mut routes = HashMap::new();
        routes.insert(
            format!("/aot-engine-{TEST_REV}-manifest.json"),
            MockResponse::Ok(engine_manifest_json(
                TEST_REV,
                pack_id,
                abi_lane,
                target_triple,
                "test",
                "test",
                &l1_file,
                &l1_archive,
                l1_uncomp,
                l1_files,
            )),
        );
        routes.insert(format!("/{l1_file}"), MockResponse::Ok(l1_archive.clone()));
        routes.insert(
            format!("/toolchain-{PINNED_RUSTC_VERSION}-manifest.json"),
            MockResponse::Ok(toolchain_manifest_json(
                pack_id,
                abi_lane,
                target_triple,
                "test",
                "test",
                &l2_file,
                rustc_relpath,
                bundles_linker,
                &l2_archive,
                l2_uncomp,
                l2_files,
            )),
        );
        routes.insert(format!("/{l2_file}"), MockResponse::Ok(l2_archive.clone()));
        let server = MockServer::start(routes);

        // Case A: Local rustc 1.100.0 + linker already present -> ONLY Layer 1 downloaded.
        let data_a = tempfile::tempdir().unwrap();
        seed_complete_cached_layer2(data_a.path(), os, target_triple);
        let probe_a = RealFsMockToolProbe::new(os, arch, probe_with_host_linker(os, arch));

        // Probing setup plan makes ZERO network calls!
        let plan_a = probe_native_setup_with(&probe_a, data_a.path(), None, Some(TEST_REV));
        assert_eq!(server.requests(), 0, "probe must make zero network calls");
        assert_eq!(plan_a.status, SetupStatus::NeedsLayer1);
        assert_eq!(
            plan_a.detected_tools.rustc.as_ref().map(|r| r.source),
            Some(ToolchainSource::Fn64CachedLayer2)
        );
        let outcome_a = install_native_speed_with(
            &plan_a,
            data_a.path(),
            Some(TEST_REV),
            &test_config(&server.base_url),
            &probe_a,
            |_| Ok(10_000_000_000),
            Arc::new(AtomicBool::new(false)),
            |_| {},
        )
        .unwrap();
        assert!(outcome_a.downloaded_layer1);
        assert!(!outcome_a.downloaded_layer2);
        let paths_a = server.paths();
        assert!(paths_a.iter().any(|p| p.contains("aot-engine-")));
        assert!(!paths_a.iter().any(|p| p.contains("toolchain-")));
        // Real #1414 subtree landed directly at `<data>/aot-engine/<rev>/engine.json`
        // (never double-nested `<data>/aot-engine/<rev>/aot-engine/<rev>`).
        assert!(data_a
            .path()
            .join("aot-engine")
            .join(TEST_REV)
            .join(ENGINE_MANIFEST)
            .is_file());
        assert!(!data_a
            .path()
            .join("aot-engine")
            .join(TEST_REV)
            .join("aot-engine")
            .exists());

        // Case B: Missing both rustc 1.100.0 and Layer 1 -> downloads Layer 2 + Layer 1.
        let data_b = tempfile::tempdir().unwrap();
        let probe_b = RealFsMockToolProbe::new(os, arch, probe_with_host_linker(os, arch));
        let before_b = server.requests();
        let plan_b = probe_native_setup_with(&probe_b, data_b.path(), None, Some(TEST_REV));
        assert_eq!(
            server.requests(),
            before_b,
            "second probe must still make zero network calls"
        );
        assert_eq!(plan_b.status, SetupStatus::NeedsSetup);

        let outcome_b = install_native_speed_with(
            &plan_b,
            data_b.path(),
            Some(TEST_REV),
            &test_config(&server.base_url),
            &probe_b,
            |_| Ok(10_000_000_000),
            Arc::new(AtomicBool::new(false)),
            |_| {},
        )
        .unwrap();
        assert!(outcome_b.downloaded_layer1);
        assert!(outcome_b.downloaded_layer2);
        assert!(data_b
            .path()
            .join("aot-engine")
            .join(TEST_REV)
            .join(ENGINE_MANIFEST)
            .is_file());
        let installed_tc = data_b
            .path()
            .join("toolchains")
            .join(cached_toolchain_dir_name(target_triple));
        assert!(installed_tc.join(rustc_relpath).is_file());
        // Verify >100-char PAX long-path entry extracted cleanly under final subtree.
        assert!(installed_tc
            .join("lib")
            .join("rustlib")
            .join(target_triple)
            .join("lib")
            .join("self-contained")
            .join("libd3dcompiler_47.a")
            .is_file());
        assert!(!installed_tc.join("toolchains").exists());

        // Re-probing now reports Ready with zero further network calls.
        let after_install = server.requests();
        let plan_ready = probe_native_setup_with(&probe_b, data_b.path(), None, Some(TEST_REV));
        assert_eq!(plan_ready.status, SetupStatus::Ready);
        let noop = install_native_speed_with(
            &plan_ready,
            data_b.path(),
            Some(TEST_REV),
            &test_config(&server.base_url),
            &probe_b,
            |_| Ok(10_000_000_000),
            Arc::new(AtomicBool::new(false)),
            |_| {},
        )
        .unwrap();
        assert!(!noop.downloaded_layer1 && !noop.downloaded_layer2);
        assert_eq!(server.requests(), after_install);
    }

    // 2. Fail-closed SHA-256 mismatch rejection (destination untouched, staging cleaned).
    #[test]
    fn installer_rejects_sha256_mismatch_and_leaves_destination_untouched() {
        let (os, arch, pack_id, abi_lane, target_triple, _) = host_tuple();
        let (l1_archive, l1_uncomp, l1_files) = build_layer1_archive(TEST_REV);
        let l1_file = format!("aot-engine-{TEST_REV}-{pack_id}.tar.zst");

        let mut tampered = l1_archive.clone();
        tampered[0] ^= 0xFF;

        let mut routes = HashMap::new();
        routes.insert(
            format!("/aot-engine-{TEST_REV}-manifest.json"),
            MockResponse::Ok(engine_manifest_json(
                TEST_REV,
                pack_id,
                abi_lane,
                target_triple,
                "test",
                "test",
                &l1_file,
                &l1_archive, // manifest declares hash of untampered archive
                l1_uncomp,
                l1_files,
            )),
        );
        routes.insert(format!("/{l1_file}"), MockResponse::Ok(tampered));
        let server = MockServer::start(routes);

        let data = tempfile::tempdir().unwrap();
        seed_complete_cached_layer2(data.path(), os, target_triple);
        let probe = RealFsMockToolProbe::new(os, arch, probe_with_host_linker(os, arch));
        let plan = probe_native_setup_with(&probe, data.path(), None, Some(TEST_REV));
        assert_eq!(plan.status, SetupStatus::NeedsLayer1);

        let err = install_native_speed_with(
            &plan,
            data.path(),
            Some(TEST_REV),
            &test_config(&server.base_url),
            &probe,
            |_| Ok(10_000_000_000),
            Arc::new(AtomicBool::new(false)),
            |_| {},
        )
        .unwrap_err();
        assert!(matches!(err, InstallerError::DigestMismatch { .. }), "{err:?}");
        assert!(!data.path().join("aot-engine").join(TEST_REV).exists());
        // Staging directory was dropped and cleaned up.
        let staging_left: Vec<_> = fs::read_dir(data.path().join(STAGING_ROOT_DIR))
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with(STAGING_DIR_PREFIX))
            })
            .collect();
        assert!(staging_left.is_empty(), "staging must be clean after failure");
    }

    // 3. HTTPS-only + strict direct pinned-host (fn64.app) + redirect rejection (B2).
    #[test]
    fn installer_enforces_https_only_pinned_hosts_and_zero_redirects_in_production() {
        let m_pol = production_manifest_policy();
        let d_pol = production_pack_download_policy();

        assert!(validate_url_with_policy("https://fn64.app/aot/manifest.json", m_pol).is_ok());
        assert!(validate_url_with_policy("https://fn64.app/aot/aot-engine.tar.zst", d_pol).is_ok());

        // Plain HTTP, loopback, non-443 port, redirecting github.com, and untrusted hosts are rejected.
        for bad in [
            "http://fn64.app/aot/manifest.json",
            "http://127.0.0.1:8080/aot/manifest.json",
            "https://127.0.0.1/aot/manifest.json",
            "https://fn64.app:8443/aot/manifest.json",
            "https://github.com/fn64/fn64/releases/download/v0.1.0/aot-engine.tar.zst",
            "https://objects.githubusercontent.com/pack.tar.zst",
            "https://evil.example.com/aot/manifest.json",
        ] {
            assert!(
                validate_url_with_policy(bad, d_pol).is_err(),
                "production direct-host zero-redirect policy must reject {bad}"
            );
        }

        // Manifest containing a redirecting GitHub release download URL is rejected cleanly.
        let (l1_archive, l1_uncomp, l1_files) = build_layer1_archive(TEST_REV);
        let github_manifest = serde_json::to_vec(&serde_json::json!({
            "schema": ENGINE_PACK_MANIFEST_SCHEMA,
            "revision": TEST_REV,
            "rustc_version": PINNED_RUSTC_VERSION,
            "engine_manifest_schema": ENGINE_MANIFEST_SCHEMA_V2,
            "artifacts": {
                "macos-arm64": {
                    "pack_id": "macos-arm64",
                    "abi_lane": "aarch64-apple-darwin",
                    "target_triple": "aarch64-apple-darwin",
                    "os": "macos",
                    "arch": "aarch64",
                    "filename": format!("aot-engine-{TEST_REV}-macos-arm64.tar.zst"),
                    "sha256": sha256_hex(&l1_archive),
                    "size_bytes": l1_archive.len(),
                    "uncompressed_bytes": l1_uncomp,
                    "file_count": l1_files,
                    "extract_subdir": format!("aot-engine/{TEST_REV}"),
                    "engine_manifest_schema": ENGINE_MANIFEST_SCHEMA_V2,
                    "rustc_version": PINNED_RUSTC_VERSION,
                    "url": "https://github.com/fn64/fn64/releases/download/aot-v1/aot-engine-macos-arm64.tar.zst"
                }
            }
        }))
        .unwrap();
        let err = parse_engine_pack_manifest(&github_manifest, TEST_REV, d_pol).unwrap_err();
        assert!(
            matches!(err, InstallerError::Http(HttpGetError::DisallowedHost)),
            "expected DisallowedHost for github.com redirect URL, got {err:?}"
        );

        // Redirect response is rejected when max_redirects == 0.
        let mut routes = HashMap::new();
        routes.insert(
            format!("/aot-engine-{TEST_REV}-manifest.json"),
            MockResponse::Redirect("/other".to_owned()),
        );
        let server = MockServer::start(routes);
        let err = https_get_with_policy(
            &format!("{}/aot-engine-{TEST_REV}-manifest.json", server.base_url),
            MAX_MANIFEST_BYTES,
            Duration::from_secs(5),
            test_loopback_policy(),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap_err();
        assert!(matches!(err, HttpGetError::RedirectDisallowed), "{err:?}");
    }

    // 4. Safe extraction rejects traversal, symlinks, stray files outside
    //    `extract_subdir/`, and uncompressed-size overflow end-to-end (B1).
    #[test]
    fn installer_rejects_malicious_tar_archives_end_to_end() {
        let (os, arch, pack_id, abi_lane, target_triple, _) = host_tuple();
        let l1_file = format!("aot-engine-{TEST_REV}-{pack_id}.tar.zst");
        let prefix = format!("aot-engine/{TEST_REV}");

        let bad_archives: Vec<(&str, Vec<u8>, u64)> = vec![
            (
                "traversal",
                {
                    let mut tb = TarBuilder::new();
                    tb.add_file("../pwned.txt", 0o644, b"evil");
                    encode_zstd_raw_frame(&tb.finish())
                },
                4096,
            ),
            (
                "stray-outside-extract-subdir",
                {
                    let mut tb = TarBuilder::new();
                    tb.add_file("stray-root.txt", 0o644, b"outside");
                    tb.add_file(&format!("{prefix}/{ENGINE_MANIFEST}"), 0o644, b"{}");
                    encode_zstd_raw_frame(&tb.finish())
                },
                4096,
            ),
            (
                "symlink",
                {
                    let mut tb = TarBuilder::new();
                    tb.add_symlink(&format!("{prefix}/fn64-discover"), "/bin/sh");
                    encode_zstd_raw_frame(&tb.finish())
                },
                4096,
            ),
            (
                "overflow",
                {
                    let mut tb = TarBuilder::new();
                    tb.add_file(&format!("{prefix}/{ENGINE_MANIFEST}"), 0o644, &vec![b'x'; 2048]);
                    encode_zstd_raw_frame(&tb.finish())
                },
                100, // manifest claims only 100 uncompressed bytes
            ),
        ];

        for (label, archive, declared_uncomp) in bad_archives {
            let mut routes = HashMap::new();
            routes.insert(
                format!("/aot-engine-{TEST_REV}-manifest.json"),
                MockResponse::Ok(engine_manifest_json(
                    TEST_REV,
                    pack_id,
                    abi_lane,
                    target_triple,
                    "test",
                    "test",
                    &l1_file,
                    &archive,
                    declared_uncomp,
                    4,
                )),
            );
            routes.insert(format!("/{l1_file}"), MockResponse::Ok(archive));
            let server = MockServer::start(routes);

            let data = tempfile::tempdir().unwrap();
            seed_complete_cached_layer2(data.path(), os, target_triple);
            let probe = RealFsMockToolProbe::new(os, arch, probe_with_host_linker(os, arch));
            let plan = probe_native_setup_with(&probe, data.path(), None, Some(TEST_REV));
            assert_eq!(plan.status, SetupStatus::NeedsLayer1);

            let err = install_native_speed_with(
                &plan,
                data.path(),
                Some(TEST_REV),
                &test_config(&server.base_url),
                &probe,
                |_| Ok(10_000_000_000),
                Arc::new(AtomicBool::new(false)),
                |_| {},
            )
            .unwrap_err();
            assert!(
                matches!(err, InstallerError::Archive(_)),
                "case {label} expected Archive error, got {err:?}"
            );
            assert!(!data.path().join("aot-engine").join(TEST_REV).exists());
            assert!(!data.path().join("pwned.txt").exists());
            assert!(!data.path().join("stray-root.txt").exists());
        }
    }

    // 5. Cooperative mid-download cancellation cleans up staging and allows clean retry (B6 bounded wait).
    #[test]
    fn installer_mid_download_cancel_cleans_staging_and_allows_retry() {
        let (os, arch, pack_id, abi_lane, target_triple, _) = host_tuple();
        let (l1_archive, l1_uncomp, l1_files) = build_layer1_archive(TEST_REV);
        let l1_file = format!("aot-engine-{TEST_REV}-{pack_id}.tar.zst");

        let mid = l1_archive.len() / 2;
        let first_chunk_sent = Arc::new(AtomicBool::new(false));
        let mut slow_routes = HashMap::new();
        slow_routes.insert(
            format!("/aot-engine-{TEST_REV}-manifest.json"),
            MockResponse::Ok(engine_manifest_json(
                TEST_REV,
                pack_id,
                abi_lane,
                target_triple,
                "test",
                "test",
                &l1_file,
                &l1_archive,
                l1_uncomp,
                l1_files,
            )),
        );
        slow_routes.insert(
            format!("/{l1_file}"),
            MockResponse::SlowChunks {
                chunks: vec![l1_archive[..mid].to_vec(), l1_archive[mid..].to_vec()],
                delay: Duration::from_secs(2),
                first_chunk_sent: Arc::clone(&first_chunk_sent),
            },
        );
        let slow_server = MockServer::start(slow_routes);

        let data = tempfile::tempdir().unwrap();
        seed_complete_cached_layer2(data.path(), os, target_triple);
        let probe = RealFsMockToolProbe::new(os, arch, probe_with_host_linker(os, arch));
        let plan = probe_native_setup_with(&probe, data.path(), None, Some(TEST_REV));
        assert_eq!(plan.status, SetupStatus::NeedsLayer1);

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_trigger = Arc::clone(&cancel);
        let worker_done = Arc::new(AtomicBool::new(false));
        let worker_done_watch = Arc::clone(&worker_done);
        let watcher = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !first_chunk_sent.load(Ordering::Acquire) {
                if worker_done_watch.load(Ordering::Acquire) {
                    return false;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for mock server first chunk"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            cancel_trigger.store(true, Ordering::Release);
            true
        });

        let err = install_native_speed_with(
            &plan,
            data.path(),
            Some(TEST_REV),
            &test_config(&slow_server.base_url),
            &probe,
            |_| Ok(10_000_000_000),
            cancel,
            |_| {},
        )
        .unwrap_err();
        worker_done.store(true, Ordering::Release);
        assert!(watcher.join().unwrap(), "worker exited before first chunk was sent");
        assert!(matches!(err, InstallerError::Cancelled), "{err:?}");
        assert!(!data.path().join("aot-engine").join(TEST_REV).exists());
        let staging_left: Vec<_> = fs::read_dir(data.path().join(STAGING_ROOT_DIR))
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with(STAGING_DIR_PREFIX))
            })
            .collect();
        assert!(staging_left.is_empty());

        // Clean retry against fast server succeeds.
        let mut fast_routes = HashMap::new();
        fast_routes.insert(
            format!("/aot-engine-{TEST_REV}-manifest.json"),
            MockResponse::Ok(engine_manifest_json(
                TEST_REV,
                pack_id,
                abi_lane,
                target_triple,
                "test",
                "test",
                &l1_file,
                &l1_archive,
                l1_uncomp,
                l1_files,
            )),
        );
        fast_routes.insert(format!("/{l1_file}"), MockResponse::Ok(l1_archive));
        let fast_server = MockServer::start(fast_routes);

        let ok = install_native_speed_with(
            &plan,
            data.path(),
            Some(TEST_REV),
            &test_config(&fast_server.base_url),
            &probe,
            |_| Ok(10_000_000_000),
            Arc::new(AtomicBool::new(false)),
            |_| {},
        )
        .unwrap();
        assert!(ok.downloaded_layer1);
        assert!(data
            .path()
            .join("aot-engine")
            .join(TEST_REV)
            .join(ENGINE_MANIFEST)
            .is_file());
    }

    // 6. Pre-flight insufficient disk space fails cleanly before downloading any pack.
    #[test]
    fn installer_preflight_disk_space_fails_before_pack_download() {
        let (os, arch, pack_id, abi_lane, target_triple, _) = host_tuple();
        let (l1_archive, l1_uncomp, l1_files) = build_layer1_archive(TEST_REV);
        let l1_file = format!("aot-engine-{TEST_REV}-{pack_id}.tar.zst");

        let mut routes = HashMap::new();
        routes.insert(
            format!("/aot-engine-{TEST_REV}-manifest.json"),
            MockResponse::Ok(engine_manifest_json(
                TEST_REV,
                pack_id,
                abi_lane,
                target_triple,
                "test",
                "test",
                &l1_file,
                &l1_archive,
                l1_uncomp,
                l1_files,
            )),
        );
        routes.insert(format!("/{l1_file}"), MockResponse::Ok(l1_archive));
        let server = MockServer::start(routes);

        let data = tempfile::tempdir().unwrap();
        seed_complete_cached_layer2(data.path(), os, target_triple);
        let probe = RealFsMockToolProbe::new(os, arch, probe_with_host_linker(os, arch));
        let plan = probe_native_setup_with(&probe, data.path(), None, Some(TEST_REV));
        assert_eq!(plan.status, SetupStatus::NeedsLayer1);

        let err = install_native_speed_with(
            &plan,
            data.path(),
            Some(TEST_REV),
            &test_config(&server.base_url),
            &probe,
            |_| Ok(512), // tiny free disk space
            Arc::new(AtomicBool::new(false)),
            |_| {},
        )
        .unwrap_err();
        assert!(
            matches!(err, InstallerError::InsufficientDiskSpace { .. }),
            "{err:?}"
        );
        // Pack archive URL was NEVER requested.
        assert!(!server.paths().iter().any(|p| p.ends_with(".tar.zst")));
    }

    // 7. Atomic install + hot activation transitions AotManager to Ready without
    //    restart + post-activation pruning respects 40-hex filter, peer shared
    //    use-locks, and locked active staging dirs (B5).
    #[test]
    fn installer_hot_activates_aot_manager_and_prunes_old_revisions_preserving_layer2() {
        let (os, arch, pack_id, abi_lane, target_triple, rustc_relpath) = host_tuple();
        let bundles_linker = os == HostOs::Windows;
        let (l1_archive, l1_uncomp, l1_files) = build_layer1_archive(TEST_REV);
        let (l2_archive, l2_uncomp, l2_files) =
            build_layer2_archive(rustc_relpath, target_triple, bundles_linker);
        let l1_file = format!("aot-engine-{TEST_REV}-{pack_id}.tar.zst");
        let l2_file = format!("toolchain-{PINNED_RUSTC_VERSION}-{pack_id}.tar.zst");

        let mut routes = HashMap::new();
        routes.insert(
            format!("/aot-engine-{TEST_REV}-manifest.json"),
            MockResponse::Ok(engine_manifest_json(
                TEST_REV,
                pack_id,
                abi_lane,
                target_triple,
                "test",
                "test",
                &l1_file,
                &l1_archive,
                l1_uncomp,
                l1_files,
            )),
        );
        routes.insert(format!("/{l1_file}"), MockResponse::Ok(l1_archive));
        routes.insert(
            format!("/toolchain-{PINNED_RUSTC_VERSION}-manifest.json"),
            MockResponse::Ok(toolchain_manifest_json(
                pack_id,
                abi_lane,
                target_triple,
                "test",
                "test",
                &l2_file,
                rustc_relpath,
                bundles_linker,
                &l2_archive,
                l2_uncomp,
                l2_files,
            )),
        );
        routes.insert(format!("/{l2_file}"), MockResponse::Ok(l2_archive));
        let server = MockServer::start(routes);

        let root = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(root.path()));

        // Seed an old 40-char revision, a non-revision folder, and a locked active staging dir.
        let old_rev_dir = root.path().join("aot-engine").join(OLD_REV);
        fs::create_dir_all(&old_rev_dir).unwrap();
        fs::write(old_rev_dir.join("stale.txt"), b"old").unwrap();

        let custom_dir = root.path().join("aot-engine").join("custom-notes");
        fs::create_dir_all(&custom_dir).unwrap();
        fs::write(custom_dir.join("keep.txt"), b"keep").unwrap();

        let active_staging = ActiveStagingDir::create(&root.path().join(STAGING_ROOT_DIR)).unwrap();
        let active_staging_path = active_staging.path().to_path_buf();

        // Start AotManager BEFORE installation: it is unavailable!
        let notified = Arc::new(AtomicUsize::new(0));
        let notified_cb = Arc::clone(&notified);
        let manager = AotManager::new_with_revision_for_test(
            &paths,
            TEST_REV,
            BesideGame::Hold,
            Play::Nothing,
            move || {
                notified_cb.fetch_add(1, Ordering::SeqCst);
            },
        );
        assert!(manager.unavailable().is_some());
        assert!(!manager.build_center_report().engine.available);

        // Run layered installer (downloads Layer 2 + Layer 1).
        let probe = RealFsMockToolProbe::new(os, arch, probe_with_host_linker(os, arch));
        let plan = probe_native_setup_with(&probe, root.path(), None, Some(TEST_REV));
        let outcome = install_native_speed_with(
            &plan,
            root.path(),
            Some(TEST_REV),
            &test_config(&server.base_url),
            &probe,
            |_| Ok(10_000_000_000),
            Arc::new(AtomicBool::new(false)),
            |_| {},
        )
        .unwrap();
        assert_eq!(outcome.installed_revision.as_deref(), Some(TEST_REV));

        // B5: Installer does NOT prune old revisions before hot activation succeeds!
        assert!(old_rev_dir.is_dir(), "old revision must remain until hot activation succeeds");
        assert!(
            active_staging_path.is_dir(),
            "locked active staging dir must never be swept"
        );
        // Even with age=0, a locked staging dir MUST NOT be swept (suspended installer protection).
        assert_eq!(
            sweep_stale_staging_dirs_older_than(root.path(), Duration::ZERO, SystemTime::now()),
            0
        );
        assert!(active_staging_path.is_dir());

        // Release the active staging lock, recreate an unlocked orphan dir, and sweep with age=0.
        drop(active_staging);
        let orphan = root
            .path()
            .join(STAGING_ROOT_DIR)
            .join("aot-install-orphan-dir");
        fs::create_dir_all(&orphan).unwrap();
        assert_eq!(
            sweep_stale_staging_dirs_older_than(root.path(), Duration::ZERO, SystemTime::now()),
            1
        );
        assert!(!orphan.exists());

        // Hot-activate AotManager in-session without restart!
        manager
            .reprobe_engine_with_probe(TEST_REV, &probe)
            .expect("hot activation must succeed");
        assert!(manager.unavailable().is_none());
        let report = manager.build_center_report();
        assert!(report.engine.available);
        assert!(notified.load(Ordering::SeqCst) > 0);

        // B5: While a peer process holds a shared use-lock on OLD_REV, pruning skips OLD_REV.
        let old_use_lock_path =
            crate::aot_manager::engine_revision_use_lock_path(&root.path().join("aot-engine"), OLD_REV);
        let peer_lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&old_use_lock_path)
            .unwrap();
        peer_lock.lock_shared().unwrap();
        assert!(
            prune_stale_engine_revisions(root.path(), TEST_REV).is_empty(),
            "in-use peer revision must not be pruned"
        );
        assert!(old_rev_dir.is_dir());
        drop(peer_lock);

        // Once peer releases lock, post-activation prune removes ONLY OLD_REV (never custom-notes, active rev, or Layer 2).
        let pruned = prune_stale_engine_revisions(root.path(), TEST_REV);
        assert_eq!(pruned, vec![OLD_REV.to_owned()]);
        assert!(!old_rev_dir.exists());
        assert!(custom_dir.is_dir(), "non-revision folder must never be pruned");
        assert!(root
            .path()
            .join("aot-engine")
            .join(TEST_REV)
            .join(ENGINE_MANIFEST)
            .is_file());
        assert!(root
            .path()
            .join("toolchains")
            .join(cached_toolchain_dir_name(target_triple))
            .join(rustc_relpath)
            .is_file());
    }

    // B3: Barrier-controlled cancellation during post-download verification prevents publication.
    #[test]
    fn installer_post_verification_cancel_prevents_commit_and_cleans_staging() {
        let (os, arch, pack_id, abi_lane, target_triple, _) = host_tuple();
        let (l1_archive, l1_uncomp, l1_files) = build_layer1_archive(TEST_REV);
        let l1_file = format!("aot-engine-{TEST_REV}-{pack_id}.tar.zst");

        let mut routes = HashMap::new();
        routes.insert(
            format!("/aot-engine-{TEST_REV}-manifest.json"),
            MockResponse::Ok(engine_manifest_json(
                TEST_REV,
                pack_id,
                abi_lane,
                target_triple,
                "test",
                "test",
                &l1_file,
                &l1_archive,
                l1_uncomp,
                l1_files,
            )),
        );
        routes.insert(format!("/{l1_file}"), MockResponse::Ok(l1_archive));
        let server = MockServer::start(routes);

        let data = tempfile::tempdir().unwrap();
        seed_complete_cached_layer2(data.path(), os, target_triple);
        let probe = RealFsMockToolProbe::new(os, arch, probe_with_host_linker(os, arch));
        let plan = probe_native_setup_with(&probe, data.path(), None, Some(TEST_REV));
        assert_eq!(plan.status, SetupStatus::NeedsLayer1);

        let cancel = Arc::new(AtomicBool::new(false));
        let entered = Arc::new(std::sync::Barrier::new(2));
        let release = Arc::new(std::sync::Barrier::new(2));

        let entered_c = Arc::clone(&entered);
        let release_c = Arc::clone(&release);
        let cancel_c = Arc::clone(&cancel);
        let canceller = std::thread::spawn(move || {
            entered_c.wait();
            cancel_c.store(true, Ordering::Release);
            release_c.wait();
        });

        let hook = || {
            entered.wait();
            release.wait();
        };
        let err = install_native_speed_inner(
            &plan,
            data.path(),
            Some(TEST_REV),
            &test_config(&server.base_url),
            &probe,
            |_| Ok(10_000_000_000),
            cancel,
            Some(&hook),
            |_| {},
        )
        .unwrap_err();
        canceller.join().unwrap();

        assert!(matches!(err, InstallerError::Cancelled), "{err:?}");
        assert!(
            !data.path().join("aot-engine").join(TEST_REV).exists(),
            "cancelled worker must never publish destination"
        );
    }

    // B4: When Layer 2 succeeds and Layer 1 fails, fresh re-probe + Retry downloads Layer 1 only.
    #[test]
    fn installer_retry_after_layer1_failure_reprobes_and_skips_installed_layer2() {
        let (os, arch, pack_id, abi_lane, target_triple, rustc_relpath) = host_tuple();
        let bundles_linker = os == HostOs::Windows;
        let (l1_archive, l1_uncomp, l1_files) = build_layer1_archive(TEST_REV);
        let (l2_archive, l2_uncomp, l2_files) =
            build_layer2_archive(rustc_relpath, target_triple, bundles_linker);
        let l1_file = format!("aot-engine-{TEST_REV}-{pack_id}.tar.zst");
        let l2_file = format!("toolchain-{PINNED_RUSTC_VERSION}-{pack_id}.tar.zst");

        // Attempt 1: Layer 2 succeeds, Layer 1 fails with tampered SHA-256.
        let mut tampered_l1 = l1_archive.clone();
        tampered_l1[0] ^= 0xAA;
        let mut routes_1 = HashMap::new();
        routes_1.insert(
            format!("/aot-engine-{TEST_REV}-manifest.json"),
            MockResponse::Ok(engine_manifest_json(
                TEST_REV,
                pack_id,
                abi_lane,
                target_triple,
                "test",
                "test",
                &l1_file,
                &l1_archive,
                l1_uncomp,
                l1_files,
            )),
        );
        routes_1.insert(format!("/{l1_file}"), MockResponse::Ok(tampered_l1));
        routes_1.insert(
            format!("/toolchain-{PINNED_RUSTC_VERSION}-manifest.json"),
            MockResponse::Ok(toolchain_manifest_json(
                pack_id,
                abi_lane,
                target_triple,
                "test",
                "test",
                &l2_file,
                rustc_relpath,
                bundles_linker,
                &l2_archive,
                l2_uncomp,
                l2_files,
            )),
        );
        routes_1.insert(format!("/{l2_file}"), MockResponse::Ok(l2_archive.clone()));
        let server_1 = MockServer::start(routes_1);

        let data = tempfile::tempdir().unwrap();
        let probe = RealFsMockToolProbe::new(os, arch, probe_with_host_linker(os, arch));
        let plan_1 = probe_native_setup_with(&probe, data.path(), None, Some(TEST_REV));
        assert_eq!(plan_1.status, SetupStatus::NeedsSetup);

        let err = install_native_speed_with(
            &plan_1,
            data.path(),
            Some(TEST_REV),
            &test_config(&server_1.base_url),
            &probe,
            |_| Ok(10_000_000_000),
            Arc::new(AtomicBool::new(false)),
            |_| {},
        )
        .unwrap_err();
        assert!(matches!(err, InstallerError::DigestMismatch { .. }), "{err:?}");

        // Attempt 2 (Retry): fresh re-probe sees installed Layer 2 -> downloads Layer 1 ONLY.
        let mut routes_2 = HashMap::new();
        routes_2.insert(
            format!("/aot-engine-{TEST_REV}-manifest.json"),
            MockResponse::Ok(engine_manifest_json(
                TEST_REV,
                pack_id,
                abi_lane,
                target_triple,
                "test",
                "test",
                &l1_file,
                &l1_archive,
                l1_uncomp,
                l1_files,
            )),
        );
        routes_2.insert(format!("/{l1_file}"), MockResponse::Ok(l1_archive));
        let server_2 = MockServer::start(routes_2);

        let fresh_plan = probe_native_setup_with(&probe, data.path(), None, Some(TEST_REV));
        assert_eq!(fresh_plan.status, SetupStatus::NeedsLayer1);
        let outcome = install_native_speed_with(
            &fresh_plan,
            data.path(),
            Some(TEST_REV),
            &test_config(&server_2.base_url),
            &probe,
            |_| Ok(10_000_000_000),
            Arc::new(AtomicBool::new(false)),
            |_| {},
        )
        .unwrap();
        assert!(outcome.downloaded_layer1);
        assert!(!outcome.downloaded_layer2);
        assert!(
            !server_2.paths().iter().any(|p| p.contains("toolchain-")),
            "Retry must not re-download already-installed Layer 2: {:?}",
            server_2.paths()
        );
    }

    // B7 + Quick Polish 1: Unstamped dev build disables auto-install; schema-less v1
    // engine.json and abi_lane mismatches are rejected.
    #[test]
    fn installer_rejects_unstamped_dev_builds_v1_engine_packs_and_abi_lane_mismatch() {
        let (os, arch, pack_id, abi_lane, target_triple, _) = host_tuple();
        let data = tempfile::tempdir().unwrap();
        seed_complete_cached_layer2(data.path(), os, target_triple);
        let probe = RealFsMockToolProbe::new(os, arch, probe_with_host_linker(os, arch));

        // 1. Unstamped dev build (`expected_revision == None`) returns ManualRequired and makes 0 requests.
        let unstamped_plan = probe_native_setup_with(&probe, data.path(), None, None);
        assert!(matches!(
            plan_install_delta(&unstamped_plan, None),
            InstallAction::ManualRequired { .. }
        ));
        let server = MockServer::start(HashMap::new());
        let err = install_native_speed_with(
            &unstamped_plan,
            data.path(),
            None,
            &test_config(&server.base_url),
            &probe,
            |_| Ok(10_000_000_000),
            Arc::new(AtomicBool::new(false)),
            |_| {},
        )
        .unwrap_err();
        assert!(matches!(err, InstallerError::NotAutoInstallable(_)), "{err:?}");
        assert_eq!(server.requests(), 0);

        // 2. Schema-less v1 engine.json inside a downloaded Layer 1 pack is rejected.
        let prefix = format!("aot-engine/{TEST_REV}");
        let v1_manifest = serde_json::to_vec(&serde_json::json!({
            "revision": TEST_REV,
            "toolchain_bin": data.path().join("toolchains").join(cached_toolchain_dir_name(target_triple)).join("bin"),
        }))
        .unwrap();
        let mut tb = TarBuilder::new();
        tb.add_file(&format!("{prefix}/{ENGINE_MANIFEST}"), 0o644, &v1_manifest);
        tb.add_file(&format!("{prefix}/{BUILDER}"), 0o755, b"stub");
        tb.add_file(&format!("{prefix}/{HOST_RECORDS}"), 0o644, b"{}\n");
        let v1_archive = encode_zstd_raw_frame(&tb.finish());
        let l1_file = format!("aot-engine-{TEST_REV}-{pack_id}.tar.zst");

        let mut routes = HashMap::new();
        routes.insert(
            format!("/aot-engine-{TEST_REV}-manifest.json"),
            MockResponse::Ok(engine_manifest_json(
                TEST_REV,
                pack_id,
                abi_lane,
                target_triple,
                "test",
                "test",
                &l1_file,
                &v1_archive,
                4096,
                4,
            )),
        );
        routes.insert(format!("/{l1_file}"), MockResponse::Ok(v1_archive.clone()));
        let v1_server = MockServer::start(routes);

        let plan = probe_native_setup_with(&probe, data.path(), None, Some(TEST_REV));
        let err = install_native_speed_with(
            &plan,
            data.path(),
            Some(TEST_REV),
            &test_config(&v1_server.base_url),
            &probe,
            |_| Ok(10_000_000_000),
            Arc::new(AtomicBool::new(false)),
            |_| {},
        )
        .unwrap_err();
        assert!(matches!(err, InstallerError::VerificationFailed(_)), "{err:?}");
        assert!(!data.path().join("aot-engine").join(TEST_REV).exists());

        // 3. Mismatched `abi_lane` is rejected before downloading pack.
        let mut mismatch_routes = HashMap::new();
        mismatch_routes.insert(
            format!("/aot-engine-{TEST_REV}-manifest.json"),
            MockResponse::Ok(engine_manifest_json(
                TEST_REV,
                pack_id,
                "wrong-abi-lane",
                target_triple,
                "test",
                "test",
                &l1_file,
                &v1_archive,
                4096,
                4,
            )),
        );
        let mismatch_server = MockServer::start(mismatch_routes);
        let err = install_native_speed_with(
            &plan,
            data.path(),
            Some(TEST_REV),
            &test_config(&mismatch_server.base_url),
            &probe,
            |_| Ok(10_000_000_000),
            Arc::new(AtomicBool::new(false)),
            |_| {},
        )
        .unwrap_err();
        assert!(matches!(err, InstallerError::InvalidManifest(_)), "{err:?}");
        assert!(!mismatch_server.paths().iter().any(|p| p.ends_with(".tar.zst")));
    }

    #[test]
    fn installer_plans_apple_clt_and_plain_english_copy() {
        let data = tempfile::tempdir().unwrap();
        let probe = MockProbe::new(HostOs::MacOs, HostArch::Aarch64);
        let plan = probe_native_setup_with(&probe, data.path(), None, Some(TEST_REV));
        assert_eq!(
            plan_install_delta(&plan, Some(TEST_REV)),
            InstallAction::InstallAppleClt
        );
        let copy = describe_setup_plan(&plan, Some(TEST_REV));
        assert!(copy.summary.contains("Apple Command Line Tools"));

        // Windows with MSVC + rustc 1.100.0 -> Layer 1 only + plain-English copy.
        let win_probe = MockProbe::new(HostOs::Windows, HostArch::X86_64)
            .with_env("VCToolsInstallDir", r"C:\VS\VC")
            .with_file(r"C:\VS\VC\bin\Hostx64\x64\link.exe", "stub")
            .with_env("WindowsSdkDir", r"C:\Kits\10")
            .with_env("WindowsSDKVersion", "10.0.22621.0")
            .with_file(r"C:\Kits\10\Lib\10.0.22621.0\ucrt\x64\ucrt.lib", "stub")
            .with_path_dir(r"C:\rust\bin")
            .with_file(r"C:\rust\bin\rustc.exe", "stub")
            .with_cmd(
                r"C:\rust\bin\rustc.exe",
                &["--version"],
                true,
                "rustc 1.100.0 (win)\n",
                "",
            );
        let win_plan = probe_native_setup_with(&win_probe, data.path(), None, Some(TEST_REV));
        assert_eq!(
            plan_install_delta(&win_plan, Some(TEST_REV)),
            InstallAction::DownloadLayers {
                need_layer1: true,
                need_layer2: false,
                pack_id: "windows-msvc",
                revision: TEST_REV.to_owned(),
                target_triple: "x86_64-pc-windows-msvc".to_owned(),
                estimated_bytes: crate::aot_manager::setup_plan::ESTIMATED_LAYER1_ENGINE_BYTES,
            }
        );
        let win_copy = describe_setup_plan(&win_plan, Some(TEST_REV));
        assert!(
            win_copy.summary.contains("Rust 1.100.0")
                && win_copy.summary.contains("MSVC")
                && win_copy.summary.contains("Native Engine"),
            "{win_copy:?}"
        );
    }

    // R3 B4/B6 cross-OS test: Windows gnullvm Layer 2 verification and setup_plan
    // rediscovery share `WINDOWS_GNULLVM_REQUIRED_WIN32_STUBS` (27 stubs) as the
    // single source of truth. Runs on BOTH macOS/Linux and Windows via HostOs::Windows.
    #[test]
    fn installer_windows_gnullvm_enforces_all_27_win32_stubs_and_rediscovers_ready() {
        assert_eq!(WINDOWS_GNULLVM_REQUIRED_WIN32_STUBS.len(), 27);
        let os = HostOs::Windows;
        let arch = HostArch::X86_64;
        let pack_id = "windows-gnullvm";
        let abi_lane = "windows-gnullvm";
        let target_triple = "x86_64-pc-windows-gnullvm";
        let rustc_relpath = "bin/rustc.exe";

        let (l1_archive, l1_uncomp, l1_files) =
            build_layer1_archive_with_discover(TEST_REV, "fn64-discover.exe");
        let l1_file = format!("aot-engine-{TEST_REV}-{pack_id}.tar.zst");
        let l2_file = format!("toolchain-{PINNED_RUSTC_VERSION}-{pack_id}.tar.zst");

        // Part 1A: Layer 2 archive with only 1 stub (missing 26) or 26 stubs (missing 1)
        // MUST be rejected by `verify_staged_layer2` before publication.
        for incomplete_stubs in [
            &["libd3dcompiler_47.a"][..],
            &WINDOWS_GNULLVM_REQUIRED_WIN32_STUBS[..WINDOWS_GNULLVM_REQUIRED_WIN32_STUBS.len() - 1],
        ] {
            let (bad_l2, bad_uncomp, bad_files) = build_layer2_archive_with_stubs(
                rustc_relpath,
                target_triple,
                true,
                incomplete_stubs,
            );
            let mut routes = HashMap::new();
            routes.insert(
                format!("/aot-engine-{TEST_REV}-manifest.json"),
                MockResponse::Ok(engine_manifest_json(
                    TEST_REV,
                    pack_id,
                    abi_lane,
                    target_triple,
                    "windows",
                    "x86_64",
                    &l1_file,
                    &l1_archive,
                    l1_uncomp,
                    l1_files,
                )),
            );
            routes.insert(format!("/{l1_file}"), MockResponse::Ok(l1_archive.clone()));
            routes.insert(
                format!("/toolchain-{PINNED_RUSTC_VERSION}-manifest.json"),
                MockResponse::Ok(toolchain_manifest_json(
                    pack_id,
                    abi_lane,
                    target_triple,
                    "windows",
                    "x86_64",
                    &l2_file,
                    rustc_relpath,
                    true,
                    &bad_l2,
                    bad_uncomp,
                    bad_files,
                )),
            );
            routes.insert(format!("/{l2_file}"), MockResponse::Ok(bad_l2));
            let server = MockServer::start(routes);

            let data = tempfile::tempdir().unwrap();
            let probe = RealFsMockToolProbe::new(os, arch, MockProbe::new(os, arch));
            let plan = probe_native_setup_with(&probe, data.path(), None, Some(TEST_REV));
            assert_eq!(plan.status, SetupStatus::NeedsSetup);
            assert_eq!(plan.abi_lane, AbiLane::WindowsGnullvm);

            let err = install_native_speed_with(
                &plan,
                data.path(),
                Some(TEST_REV),
                &test_config(&server.base_url),
                &probe,
                |_| Ok(10_000_000_000),
                Arc::new(AtomicBool::new(false)),
                |_| {},
            )
            .unwrap_err();
            assert!(
                matches!(&err, InstallerError::VerificationFailed(msg) if msg.contains("Win32 import stub")),
                "expected missing Win32 stub rejection for {} stub(s), got {err:?}",
                incomplete_stubs.len()
            );
            assert!(
                !data
                    .path()
                    .join("toolchains")
                    .join(cached_toolchain_dir_name(target_triple))
                    .exists(),
                "incomplete Windows Layer 2 must never be published"
            );
        }

        // Part 1B: On disk, a Windows toolchain missing stubs (both 26/27 and 1/27) is NOT
        // accepted as `Ready` or `NeedsLayer1` by `setup_plan::probe_native_setup_with`.
        let win_probe = RealFsMockToolProbe::new(os, arch, MockProbe::new(os, arch));
        for keep_count in [WINDOWS_GNULLVM_REQUIRED_WIN32_STUBS.len() - 1, 1] {
            let incomplete_data = tempfile::tempdir().unwrap();
            seed_complete_cached_layer2(incomplete_data.path(), os, target_triple);
            let sc_dir = incomplete_data
                .path()
                .join("toolchains")
                .join(cached_toolchain_dir_name(target_triple))
                .join("lib")
                .join("rustlib")
                .join(target_triple)
                .join("lib")
                .join("self-contained");
            for stub in &WINDOWS_GNULLVM_REQUIRED_WIN32_STUBS[keep_count..] {
                fs::remove_file(sc_dir.join(stub)).unwrap();
            }
            let incomplete_plan =
                probe_native_setup_with(&win_probe, incomplete_data.path(), None, Some(TEST_REV));
            assert_ne!(incomplete_plan.status, SetupStatus::Ready);
            assert_ne!(incomplete_plan.status, SetupStatus::NeedsLayer1);
            assert!(incomplete_plan.detected_tools.linker.is_none());
            assert!(incomplete_plan
                .missing_layers
                .iter()
                .any(|l| l.id == LayerId::WindowsGnullvmStubs));
        }

        // Part 1C: Alternate valid linker location (`bin/rust-lld.exe` without
        // `lib/rustlib/<triple>/bin/rust-lld.exe`, plus `crt2.o` and all 27 stubs)
        // passes `verify_staged_layer2` and is rediscovered by `setup_plan`.
        let alt_lld_data = tempfile::tempdir().unwrap();
        seed_complete_cached_layer2(alt_lld_data.path(), os, target_triple);
        let alt_tc_root = alt_lld_data
            .path()
            .join("toolchains")
            .join(cached_toolchain_dir_name(target_triple));
        fs::remove_file(
            alt_tc_root
                .join("lib")
                .join("rustlib")
                .join(target_triple)
                .join("bin")
                .join("rust-lld.exe"),
        )
        .unwrap();
        fs::write(alt_tc_root.join("bin").join("rust-lld.exe"), b"lld").unwrap();
        let alt_artifact = ToolchainPackArtifact {
            pack_id: pack_id.to_owned(),
            abi_lane: abi_lane.to_owned(),
            target_triple: target_triple.to_owned(),
            os: "windows".to_owned(),
            arch: "x86_64".to_owned(),
            filename: l2_file.clone(),
            sha256: "0".repeat(64),
            size_bytes: 1,
            uncompressed_bytes: 1,
            file_count: 1,
            extract_subdir: format!("toolchains/{}", cached_toolchain_dir_name(target_triple)),
            rustc_relpath: rustc_relpath.to_owned(),
            bundles_linker: true,
            url: None,
        };
        verify_staged_layer2(&alt_tc_root, &alt_artifact, &win_probe)
            .expect("bin/rust-lld.exe alternate linker path must pass verify_staged_layer2");
        let alt_plan =
            probe_native_setup_with(&win_probe, alt_lld_data.path(), None, Some(TEST_REV));
        assert_eq!(alt_plan.status, SetupStatus::NeedsLayer1);
        assert_eq!(
            alt_plan.detected_tools.linker.as_ref().map(|l| l.kind),
            Some(LinkerKind::WindowsGnullvmBundled)
        );

        // Part 2: Complete Windows Layer 2 archive (rust-lld.exe + crt2.o + all 27 stubs)
        // passes staging verification, is rediscovered as `NeedsLayer1` before Layer 1,
        // and flips to `Ready` after Layer 1 installs (downloading Layer 1 only on Retry).
        let (good_l2, good_uncomp, good_files) =
            build_layer2_archive(rustc_relpath, target_triple, true);
        let mut tampered_l1 = l1_archive.clone();
        tampered_l1[0] ^= 0x5A;

        let mut routes_l2_only = HashMap::new();
        routes_l2_only.insert(
            format!("/aot-engine-{TEST_REV}-manifest.json"),
            MockResponse::Ok(engine_manifest_json(
                TEST_REV,
                pack_id,
                abi_lane,
                target_triple,
                "windows",
                "x86_64",
                &l1_file,
                &l1_archive,
                l1_uncomp,
                l1_files,
            )),
        );
        routes_l2_only.insert(format!("/{l1_file}"), MockResponse::Ok(tampered_l1));
        routes_l2_only.insert(
            format!("/toolchain-{PINNED_RUSTC_VERSION}-manifest.json"),
            MockResponse::Ok(toolchain_manifest_json(
                pack_id,
                abi_lane,
                target_triple,
                "windows",
                "x86_64",
                &l2_file,
                rustc_relpath,
                true,
                &good_l2,
                good_uncomp,
                good_files,
            )),
        );
        routes_l2_only.insert(format!("/{l2_file}"), MockResponse::Ok(good_l2));
        let server_1 = MockServer::start(routes_l2_only);

        let data = tempfile::tempdir().unwrap();
        let initial_plan = probe_native_setup_with(&win_probe, data.path(), None, Some(TEST_REV));
        assert_eq!(initial_plan.status, SetupStatus::NeedsSetup);

        // Layer 2 installs & verifies cleanly; tampered Layer 1 aborts before Layer 1 commit.
        let err = install_native_speed_with(
            &initial_plan,
            data.path(),
            Some(TEST_REV),
            &test_config(&server_1.base_url),
            &win_probe,
            |_| Ok(10_000_000_000),
            Arc::new(AtomicBool::new(false)),
            |_| {},
        )
        .unwrap_err();
        assert!(matches!(err, InstallerError::DigestMismatch { .. }), "{err:?}");

        // Before Layer 1: setup_plan rediscovers the complete downloaded Windows Layer 2
        // toolchain + bundled linker + all 27 stubs as `SetupStatus::NeedsLayer1`!
        let after_l2_plan = probe_native_setup_with(&win_probe, data.path(), None, Some(TEST_REV));
        assert_eq!(after_l2_plan.status, SetupStatus::NeedsLayer1);
        assert_eq!(
            after_l2_plan.detected_tools.rustc.as_ref().map(|r| r.source),
            Some(ToolchainSource::Fn64CachedLayer2)
        );
        assert_eq!(
            after_l2_plan.detected_tools.linker.as_ref().map(|l| l.kind),
            Some(LinkerKind::WindowsGnullvmBundled)
        );

        // Retry with valid Layer 1 downloads Layer 1 ONLY and flips setup_plan to `Ready`.
        let mut routes_l1_only = HashMap::new();
        routes_l1_only.insert(
            format!("/aot-engine-{TEST_REV}-manifest.json"),
            MockResponse::Ok(engine_manifest_json(
                TEST_REV,
                pack_id,
                abi_lane,
                target_triple,
                "windows",
                "x86_64",
                &l1_file,
                &l1_archive,
                l1_uncomp,
                l1_files,
            )),
        );
        routes_l1_only.insert(format!("/{l1_file}"), MockResponse::Ok(l1_archive));
        let server_2 = MockServer::start(routes_l1_only);

        let outcome = install_native_speed_with(
            &after_l2_plan,
            data.path(),
            Some(TEST_REV),
            &test_config(&server_2.base_url),
            &win_probe,
            |_| Ok(10_000_000_000),
            Arc::new(AtomicBool::new(false)),
            |_| {},
        )
        .unwrap();
        assert!(outcome.downloaded_layer1);
        assert!(!outcome.downloaded_layer2);
        assert!(!server_2.paths().iter().any(|p| p.contains("toolchain-")));

        let ready_plan = probe_native_setup_with(&win_probe, data.path(), None, Some(TEST_REV));
        assert_eq!(ready_plan.status, SetupStatus::Ready);
        assert_eq!(ready_plan.abi_lane, AbiLane::WindowsGnullvm);
    }

    #[test]
    fn installer_atomic_replace_dir_retries_windows_defender_locks_and_rolls_back_on_failure() {
        let root = tempfile::tempdir().unwrap();
        let staging = root.path().join("staging");
        let staged_dir = staging.join("staged-engine");
        let dest_dir = root.path().join("aot-engine").join(TEST_REV);
        fs::create_dir_all(&staged_dir).unwrap();
        fs::create_dir_all(&dest_dir).unwrap();
        fs::write(staged_dir.join("marker.txt"), b"new-engine").unwrap();
        fs::write(dest_dir.join("marker.txt"), b"old-engine").unwrap();

        // Simulate transient Defender locks (OS error 32 then 5) on both backup and swap renames.
        let mut sleeps = Vec::new();
        let mut backup_locks = 0usize;
        let mut swap_locks = 0usize;
        atomic_replace_dir_with(&staged_dir, &dest_dir, |from, to| {
            crate::aot_manager::retry_transient_rename_with(
                crate::aot_manager::WINDOWS_RENAME_MAX_ATTEMPTS,
                crate::aot_manager::WINDOWS_RENAME_BASE_DELAY,
                crate::aot_manager::WINDOWS_RENAME_MAX_DELAY,
                || {
                    if from == dest_dir && backup_locks < 1 {
                        backup_locks += 1;
                        return Err(io::Error::from_raw_os_error(32));
                    }
                    if from == staged_dir && to == dest_dir && swap_locks < 2 {
                        swap_locks += 1;
                        return Err(io::Error::from_raw_os_error(if swap_locks == 1 {
                            32
                        } else {
                            5
                        }));
                    }
                    fs::rename(from, to)
                },
                |delay| sleeps.push(delay),
            )
        })
        .unwrap();
        assert_eq!(backup_locks, 1);
        assert_eq!(swap_locks, 2);
        assert_eq!(
            sleeps,
            vec![
                Duration::from_millis(25),
                Duration::from_millis(25),
                Duration::from_millis(50),
            ]
        );
        assert_eq!(fs::read(dest_dir.join("marker.txt")).unwrap(), b"new-engine");
        assert!(!staged_dir.exists());

        // Permanent sharing violation during swap restores the previous `dest_dir` cleanly.
        let staged_v2 = staging.join("staged-v2");
        fs::create_dir_all(&staged_v2).unwrap();
        fs::write(staged_v2.join("marker.txt"), b"broken-v2").unwrap();
        let mut rollback_locks = 0usize;
        let err = atomic_replace_dir_with(&staged_v2, &dest_dir, |from, to| {
            crate::aot_manager::retry_transient_rename_with(
                crate::aot_manager::WINDOWS_RENAME_MAX_ATTEMPTS,
                crate::aot_manager::WINDOWS_RENAME_BASE_DELAY,
                crate::aot_manager::WINDOWS_RENAME_MAX_DELAY,
                || {
                    if from == staged_v2 && to == dest_dir {
                        return Err(io::Error::from_raw_os_error(32));
                    }
                    if to == dest_dir && rollback_locks < 1 {
                        rollback_locks += 1;
                        return Err(io::Error::from_raw_os_error(5));
                    }
                    fs::rename(from, to)
                },
                |_| {},
            )
        })
        .unwrap_err();
        assert!(matches!(err, InstallerError::Io(ref io_err) if io_err.raw_os_error() == Some(32)));
        assert_eq!(rollback_locks, 1);
        assert_eq!(fs::read(dest_dir.join("marker.txt")).unwrap(), b"new-engine");
        assert_eq!(fs::read(staged_v2.join("marker.txt")).unwrap(), b"broken-v2");
    }

    #[test]
    fn installer_atomic_replace_dir_preserves_sibling_backup_across_staging_drop_on_exhausted_rollback()
    {
        let data_dir = tempfile::tempdir().unwrap();
        let staging_root = data_dir.path().join(STAGING_ROOT_DIR);
        let dest_dir = data_dir.path().join("aot-engine").join(TEST_REV);
        fs::create_dir_all(&dest_dir).unwrap();
        fs::write(dest_dir.join("marker.txt"), b"previous-good-engine").unwrap();

        let active_staging = ActiveStagingDir::create(&staging_root).unwrap();
        let staged_dir = active_staging.path().join("staged-new");
        fs::create_dir_all(&staged_dir).unwrap();
        fs::write(staged_dir.join("marker.txt"), b"candidate-engine").unwrap();

        let mut recorded_backup: Option<PathBuf> = None;
        let err = atomic_replace_dir_with(&staged_dir, &dest_dir, |from, to| {
            if from == dest_dir {
                recorded_backup = Some(to.to_path_buf());
                return fs::rename(from, to);
            }
            crate::aot_manager::retry_transient_rename_with(
                crate::aot_manager::WINDOWS_RENAME_MAX_ATTEMPTS,
                crate::aot_manager::WINDOWS_RENAME_BASE_DELAY,
                crate::aot_manager::WINDOWS_RENAME_MAX_DELAY,
                || {
                    if from == staged_dir && to == dest_dir {
                        return Err(io::Error::from_raw_os_error(32));
                    }
                    if to == dest_dir {
                        return Err(io::Error::from_raw_os_error(5));
                    }
                    fs::rename(from, to)
                },
                |_| {},
            )
        })
        .unwrap_err();

        // Simulate installer error cleanup dropping `.staging/aot-install-*`.
        drop(active_staging);

        let backup_path = recorded_backup.expect("backup directory must have been created");
        assert!(
            !backup_path.starts_with(&staging_root),
            "backup must live outside auto-deleted staging root: {}",
            backup_path.display()
        );
        assert!(
            backup_path.is_dir(),
            "preserved backup must survive ActiveStagingDir::drop: {}",
            backup_path.display()
        );
        assert_eq!(
            fs::read(backup_path.join("marker.txt")).unwrap(),
            b"previous-good-engine"
        );
        assert!(!dest_dir.exists());

        let msg = err.to_string();
        assert!(
            msg.contains("rollback restore") && msg.contains("previous backup preserved at"),
            "error must report both commit/restore failure and backup preservation: {msg}"
        );
        assert!(
            msg.contains(&backup_path.display().to_string()),
            "error must include preserved backup path {}: {msg}",
            backup_path.display()
        );
        assert!(
            msg.contains(&io::Error::from_raw_os_error(32).to_string())
                && msg.contains(&io::Error::from_raw_os_error(5).to_string()),
            "error must surface both commit (32) and restore (5) errors: {msg}"
        );
    }
}
