//! Detect-first, zero-network local toolchain & linker prober (`NativeSetupPlan`).
//!
//! Probes what the host ALREADY has installed before recommending any download:
//! 1. fn64-cached Layer 2 (`<data>/toolchains/rustc-1.100.0-<target>/bin/rustc[.exe]`)
//!    with strict `rustc 1.100.0` version verification.
//! 2. Existing `rustup` toolchain `1.100.0` (and whether `rustup` itself is present
//!    so remediation can recommend `rustup toolchain install 1.100.0 --profile minimal`).
//! 3. Exact pinned `rustc 1.100.0` on `PATH` (rejecting wrong versions such as
//!    `1.99.0` or `1.101.0` cleanly while recording the detected version string).
//! 4. Host linker & SDK:
//!    - Windows: MSVC `vswhere.exe` / `link.exe` + Windows SDK `ucrt.lib` selects
//!      `x86_64-pc-windows-msvc`; when absent, selects self-contained
//!      `x86_64-pc-windows-gnullvm` + minimal `mingw-w64` link stubs (zero 6 GB
//!      Visual Studio install).
//!    - macOS: Apple Command Line Tools (`xcode-select -p` + `clang` / `ld`).
//!    - Linux: system `cc` / linker + `libasound` / Wayland/X11 / Vulkan loader hints.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Serialize;

use super::engine_manifest::{self, ENGINE_MANIFEST_SCHEMA_V2};
use super::{ENGINE_MANIFEST, HOST_RECORDS};
use crate::profile_paths::ProfilePaths;

/// Exact pinned Rust compiler version required by fn64 native AOT (matches `rust-toolchain.toml`).
pub const PINNED_RUSTC_VERSION: &str = "1.100.0";

/// JSON schema identifier for `NativeSetupPlan`.
pub const SETUP_PLAN_SCHEMA: &str = "fn64.native-setup-plan.v1";

/// Estimated compressed download size for Layer 1 (prebuilt `fn64-discover`,
/// stripped `shell.jsonl`, and host `.rlib` pack).
pub const ESTIMATED_LAYER1_ENGINE_BYTES: u64 = 38_000_000;

/// Estimated compressed download size for Layer 2 (pinned `rustc 1.100.0` minimal
/// compiler + standard library).
pub const ESTIMATED_LAYER2_TOOLCHAIN_BYTES: u64 = 75_000_000;

/// Estimated compressed download size for self-contained Windows `gnullvm`
/// `lld` linker + minimal `mingw-w64` link stubs (zero Visual Studio install).
pub const ESTIMATED_WINDOWS_GNULLVM_STUBS_BYTES: u64 = 18_000_000;

/// Minimum ZPL-2.1 `mingw-w64` UCRT Win32 `.a` import stubs required beyond
/// Rust's `rust-mingw` component so `fn64-shell-play` links cleanly with zero
/// Visual Studio or MSYS2 on `PATH`. Must match
/// `scripts/package-aot-layer2.py::WINDOWS_GNULLVM_REQUIRED_WIN32_STUBS`.
pub const WINDOWS_GNULLVM_REQUIRED_WIN32_STUBS: &[&str] = &[
    "libadvapi32.a",
    "libbcrypt.a",
    "libcfgmgr32.a",
    "libcomdlg32.a",
    "libcrypt32.a",
    "libd3d12.a",
    "libd3dcompiler_47.a",
    "libdwmapi.a",
    "libdxgi.a",
    "libdxguid.a",
    "libgdi32.a",
    "libhid.a",
    "libimm32.a",
    "libole32.a",
    "liboleaut32.a",
    "libopengl32.a",
    "libpropsys.a",
    "libsecur32.a",
    "libsetupapi.a",
    "libshcore.a",
    "libshell32.a",
    "libucrt.a",
    "libucrtbase.a",
    "libuuid.a",
    "libuxtheme.a",
    "libversion.a",
    "libwinmm.a",
];

/// Host operating system evaluated by the prober.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
pub enum HostOs {
    Windows,
    MacOs,
    Linux,
}

/// Host CPU architecture evaluated by the prober.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
pub enum HostArch {
    X86_64,
    Aarch64,
}

/// Selected ABI / packaging lane for Layer 1 and Layer 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum AbiLane {
    #[serde(rename = "windows-msvc")]
    WindowsMsvc,
    #[serde(rename = "windows-gnullvm")]
    WindowsGnullvm,
    #[serde(rename = "aarch64-apple-darwin")]
    Aarch64AppleDarwin,
    #[serde(rename = "x86_64-apple-darwin")]
    X86_64AppleDarwin,
    #[serde(rename = "x86_64-unknown-linux-gnu")]
    X86_64UnknownLinuxGnu,
    #[serde(rename = "aarch64-unknown-linux-gnu")]
    Aarch64UnknownLinuxGnu,
}

impl AbiLane {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WindowsMsvc => "windows-msvc",
            Self::WindowsGnullvm => "windows-gnullvm",
            Self::Aarch64AppleDarwin => "aarch64-apple-darwin",
            Self::X86_64AppleDarwin => "x86_64-apple-darwin",
            Self::X86_64UnknownLinuxGnu => "x86_64-unknown-linux-gnu",
            Self::Aarch64UnknownLinuxGnu => "aarch64-unknown-linux-gnu",
        }
    }
}

/// Overall local readiness verdict for native AOT compilation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupStatus {
    /// Layer 1 engine, pinned Rust `1.100.0`, and host linker/SDK are all present.
    Ready,
    /// Compiler and linker are ready; only the revision-matched Layer 1 engine is missing.
    NeedsLayer1,
    /// Layer 1 and host linker are ready; pinned Rust `1.100.0` is missing.
    NeedsToolchain,
    /// Layer 1 and pinned Rust `1.100.0` are ready; host linker/SDK is missing.
    NeedsLinker,
    /// Two or more prerequisites are missing (fresh install or multi-layer setup).
    NeedsSetup,
}

/// Where the verified pinned `rustc 1.100.0` binary was discovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolchainSource {
    Fn64CachedLayer2,
    RustupPinned,
    PathPinned,
}

/// Verified pinned `rustc 1.100.0` installation already present on the machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DetectedToolchain {
    pub source: ToolchainSource,
    pub rustc_path: PathBuf,
    pub bin_dir: PathBuf,
    pub version: String,
    pub version_output: String,
}

/// A `rustc` binary found locally whose version does not equal `1.100.0`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MismatchedRustc {
    pub source: String,
    pub path: PathBuf,
    pub detected_version: String,
    pub version_output: String,
    pub required_version: String,
}

/// Local `rustup` installation metadata (probed strictly offline).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DetectedRustup {
    pub path: PathBuf,
    pub version: Option<String>,
    pub has_pinned_toolchain: bool,
    pub installed_toolchains: Vec<String>,
}

/// Kind of host linker / SDK satisfied on this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkerKind {
    WindowsMsvc,
    WindowsGnullvmBundled,
    MacosAppleClt,
    LinuxSystemCc,
}

/// Detected host linker and SDK paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DetectedLinker {
    pub kind: LinkerKind,
    pub path: Option<PathBuf>,
    pub sdk_path: Option<PathBuf>,
    pub details: String,
}

/// Verified Layer 1 native engine directory matching the running build revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DetectedLayer1Engine {
    pub revision: String,
    pub engine_dir: PathBuf,
}

/// Linux native audio/display/Vulkan library probe summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LinuxDevLibraries {
    pub libasound_present: bool,
    pub wayland_or_x11_present: bool,
    pub vulkan_loader_present: bool,
    pub missing_hints: Vec<String>,
}

/// Compatible host C99 compiler flavor for fast C-shard compilation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CShardCompilerFlavor {
    Clang,
    ClangCl,
    Gcc,
}

/// Detected host C99 compiler usable by `--shard-backend auto` (C shards).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DetectedCShardCompiler {
    pub flavor: CShardCompilerFlavor,
    pub path: PathBuf,
    pub details: String,
}

/// Default shard compiler backend selected by `--shard-backend auto` on this host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ShardBackendSelection {
    C,
    Rust,
}

/// All local tools and layers detected on this machine without network access.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct DetectedTools {
    pub layer1_engine: Option<DetectedLayer1Engine>,
    pub rustc: Option<DetectedToolchain>,
    pub rustup: Option<DetectedRustup>,
    pub mismatched_rustc: Vec<MismatchedRustc>,
    pub linker: Option<DetectedLinker>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub c_shard_compiler: Option<DetectedCShardCompiler>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub linux_dev_libs: Option<LinuxDevLibraries>,
}

/// Typed identifier for a missing setup prerequisite.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LayerId {
    Layer1Engine,
    Layer2Toolchain,
    WindowsGnullvmStubs,
    MacosAppleClt,
    LinuxLinker,
    LinuxDevLibraries,
}

/// One missing layer or prerequisite with its estimated download cost.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MissingLayer {
    pub id: LayerId,
    pub title: String,
    pub estimated_download_bytes: u64,
    pub reason: String,
}

/// Actionable remediation step with optional copy-paste CLI command and doc URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemediationStep {
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc_url: Option<String>,
    pub details: String,
}

/// Strongly-typed detect-first local setup plan returned by `probe_native_setup`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NativeSetupPlan {
    pub schema: String,
    pub status: SetupStatus,
    pub pinned_rustc_version: String,
    pub target_triple: String,
    pub abi_lane: AbiLane,
    pub default_shard_backend: ShardBackendSelection,
    pub detected_tools: DetectedTools,
    pub missing_layers: Vec<MissingLayer>,
    pub total_download_bytes: u64,
    pub remediation_steps: Vec<RemediationStep>,
}

/// Captured stdout/stderr/status from an offline local tool invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Testable zero-network probe seam for local filesystem, environment, and tool queries.
pub trait EnvProbe {
    fn host_os(&self) -> HostOs;
    fn host_arch(&self) -> HostArch;
    fn env_var(&self, key: &str) -> Option<String>;
    fn path_dirs(&self) -> Vec<PathBuf>;
    fn is_file(&self, path: &Path) -> bool;
    fn is_dir(&self, path: &Path) -> bool;
    fn read_to_string(&self, path: &Path) -> Option<String>;
    fn read_dir_names(&self, dir: &Path) -> Vec<String>;
    fn run_command(&self, program: &Path, args: &[&str]) -> Option<CommandOutput>;
    /// Smoke-compile a small freestanding C99 probe into a native object and
    /// return the raw object bytes (with `CL`/`_CL_`/`CCC_OVERRIDE_OPTIONS`
    /// stripped). Returns `None` if compilation fails.
    fn compile_c_probe(
        &self,
        compiler: &Path,
        flags: &[String],
        clang_cl_style: bool,
        source: &str,
    ) -> Option<Vec<u8>>;
}

/// Live local-host implementation of [`EnvProbe`]. Never touches the network.
pub struct SystemProbe;

impl EnvProbe for SystemProbe {
    fn host_os(&self) -> HostOs {
        #[cfg(windows)]
        {
            HostOs::Windows
        }
        #[cfg(target_os = "macos")]
        {
            HostOs::MacOs
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            HostOs::Linux
        }
    }

    fn host_arch(&self) -> HostArch {
        #[cfg(target_arch = "aarch64")]
        {
            HostArch::Aarch64
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            HostArch::X86_64
        }
    }

    fn env_var(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }

    fn path_dirs(&self) -> Vec<PathBuf> {
        std::env::var_os("PATH")
            .map(|raw| std::env::split_paths(&raw).collect())
            .unwrap_or_default()
    }

    fn is_file(&self, path: &Path) -> bool {
        path.is_file()
    }

    fn is_dir(&self, path: &Path) -> bool {
        path.is_dir()
    }

    fn read_to_string(&self, path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn read_dir_names(&self, dir: &Path) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        names.sort();
        names
    }

    fn run_command(&self, program: &Path, args: &[&str]) -> Option<CommandOutput> {
        let mut cmd = build_probe_command(program, args);
        let output = cmd.output().ok()?;
        Some(CommandOutput {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    fn compile_c_probe(
        &self,
        compiler: &Path,
        flags: &[String],
        clang_cl_style: bool,
        source: &str,
    ) -> Option<Vec<u8>> {
        let temp = create_c_probe_tempdir_in(&std::env::temp_dir()).ok()?;
        let dir = strip_windows_verbatim_prefix(temp.path().to_path_buf());
        let ext = if cfg!(windows) { "obj" } else { "o" };
        let input = dir.join("probe.c");
        let output = dir.join(format!("probe.{ext}"));
        std::fs::write(&input, source).ok()?;
        let mut cmd = build_probe_command(compiler, &[]);
        for flag in flags {
            cmd.arg(flag);
        }
        cmd.arg(&input);
        if clang_cl_style {
            let mut out_arg = std::ffi::OsString::from("/Fo");
            out_arg.push(output.as_os_str());
            cmd.arg(out_arg);
        } else {
            cmd.arg("-o").arg(&output);
        }
        let out = cmd.output().ok()?;
        if !out.status.success() {
            return None;
        }
        std::fs::read(&output).ok()
    }
}

/// Create a strictly exclusive temporary directory (`O_CREAT | O_EXCL` via
/// `tempfile::Builder`) for freestanding C99 smoke probes so cleanup can never
/// remove a pre-existing directory or its contents.
fn create_c_probe_tempdir_in(parent: &Path) -> std::io::Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix("fn64-c-probe-")
        .tempdir_in(parent)
}

fn strip_windows_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(text) = path.to_str() {
            if let Some(unc) = text
                .strip_prefix(r"\\?\UNC\")
                .or_else(|| text.strip_prefix(r"\\?\unc\"))
            {
                return PathBuf::from(format!(r"\\{unc}"));
            }
            if let Some(stripped) = text.strip_prefix(r"\\?\") {
                return PathBuf::from(stripped);
            }
        }
    }
    path
}

/// Build an offline local probe `Command` with `RUSTUP_AUTO_INSTALL=0` so
/// `rustup` proxy shims never trigger an unexpected toolchain download, and
/// strip compiler flag-injecting environment variables (`CL`, `_CL_`,
/// `CCC_OVERRIDE_OPTIONS`).
fn build_probe_command(program: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .env("RUSTUP_AUTO_INSTALL", "0")
        .env_remove("CL")
        .env_remove("_CL_")
        .env_remove("CCC_OVERRIDE_OPTIONS")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Strictly parse `rustc --version` output (e.g. `rustc 1.100.0 (hash date)`)
/// and return the version token (`1.100.0`, `1.99.0`, `1.100.0-nightly`, etc.).
pub fn parse_rustc_version(stdout: &str) -> Option<String> {
    let line = stdout.lines().find(|l| !l.trim().is_empty())?.trim();
    let rest = line.strip_prefix("rustc ")?;
    let token = rest.split_whitespace().next()?;
    let bytes = token.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_digit() || !token.contains('.') {
        return None;
    }
    Some(token.to_owned())
}

/// Returns true only when `version` matches [`PINNED_RUSTC_VERSION`] verbatim
/// (rejecting wrong releases such as `1.99.0`/`1.101.0` and prereleases such
/// as `1.100.0-nightly`).
pub fn is_exact_pinned_rustc_version(version: &str) -> bool {
    version == PINNED_RUSTC_VERSION
}

/// Directory name under `<data>/toolchains/` for fn64's cached Layer 2 compiler.
pub fn cached_toolchain_dir_name(target_triple: &str) -> String {
    format!("rustc-{PINNED_RUSTC_VERSION}-{target_triple}")
}

/// Probe the current host using [`SystemProbe`] and [`ProfilePaths`].
pub fn probe_native_setup(paths: &ProfilePaths) -> NativeSetupPlan {
    let data_dir = paths
        .aot_engine_dir()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| paths.aot_engine_dir());
    let sibling_engine_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let expected_revision = super::cli_build::expected_revision();
    probe_native_setup_with(
        &SystemProbe,
        &data_dir,
        sibling_engine_dir.as_deref(),
        expected_revision,
    )
}

/// Discover a strictly verified `rustc 1.100.0` `bin` directory for decoupled
/// Layer 1 `engine.json` v2 loading (cached Layer 2 -> `rustup` `1.100.0` ->
/// exact `1.100.0` on `PATH`). Never accepts a wrong `rustc` version.
pub(super) fn discover_verified_toolchain_bin(
    data_dir: Option<&Path>,
    probe: &dyn EnvProbe,
) -> Result<DetectedToolchain, String> {
    let host_os = probe.host_os();
    let host_arch = probe.host_arch();
    let (target_triple, abi_lane, _linker) = select_target_and_probe_host_linker(host_os, host_arch, probe);
    let mut mismatched = Vec::new();

    if let Some(root) = data_dir {
        if let Some(found) = probe_cached_layer2(root, target_triple, host_os, probe, &mut mismatched) {
            return Ok(found);
        }
    }

    let (_, rustup_tc) = probe_rustup(target_triple, abi_lane, host_os, probe, &mut mismatched);
    if let Some(found) = rustup_tc {
        return Ok(found);
    }

    if let Some(found) = probe_path_rustc(abi_lane, host_os, probe, &mut mismatched) {
        return Ok(found);
    }

    if let Some(bad) = mismatched.first() {
        return Err(format!(
            "found rustc {} at {}, but fn64 requires exact rustc {PINNED_RUSTC_VERSION} ({})",
            bad.detected_version,
            bad.path.display(),
            super::INSTALL_REMEDY
        ));
    }
    Err(format!(
        "no verified Rust {PINNED_RUSTC_VERSION} Layer 2 toolchain found (checked toolchains/{}, rustup {PINNED_RUSTC_VERSION}, and PATH): {}",
        cached_toolchain_dir_name(target_triple),
        super::INSTALL_REMEDY
    ))
}

/// Verify that `bin_dir/rustc[.exe]` exists and reports exact `rustc 1.100.0`.
pub(super) fn verify_exact_rustc_in_bin(
    bin_dir: &Path,
    probe: &dyn EnvProbe,
) -> Result<DetectedToolchain, String> {
    let host_os = probe.host_os();
    let rustc_name = exe_name(host_os, "rustc");
    let rustc_path = join_segments(host_os, bin_dir, &[rustc_name]);
    if !probe.is_file(&rustc_path) {
        return Err(format!(
            "the engine's Rust toolchain is gone from {}: {}",
            bin_dir.display(),
            super::INSTALL_REMEDY
        ));
    }
    let output = probe
        .run_command(&rustc_path, &["--version"])
        .filter(|o| o.success)
        .ok_or_else(|| {
            format!(
                "cannot execute rustc at {} to verify version {PINNED_RUSTC_VERSION}: {}",
                rustc_path.display(),
                super::INSTALL_REMEDY
            )
        })?;
    let trimmed = output.stdout.trim().to_owned();
    let version = parse_rustc_version(&trimmed).ok_or_else(|| {
        format!(
            "unrecognized rustc --version output at {} ({trimmed:?}): {}",
            rustc_path.display(),
            super::INSTALL_REMEDY
        )
    })?;
    if !is_exact_pinned_rustc_version(&version) {
        return Err(format!(
            "the engine's Rust toolchain at {} is rustc {version}, expected exact rustc {PINNED_RUSTC_VERSION}: {}",
            rustc_path.display(),
            super::INSTALL_REMEDY
        ));
    }
    Ok(DetectedToolchain {
        source: ToolchainSource::Fn64CachedLayer2,
        rustc_path,
        bin_dir: bin_dir.to_path_buf(),
        version,
        version_output: trimmed,
    })
}

/// Core testable entry point that runs purely through `probe` with zero network calls.
pub fn probe_native_setup_with(
    probe: &dyn EnvProbe,
    data_dir: &Path,
    sibling_engine_dir: Option<&Path>,
    expected_revision: Option<&str>,
) -> NativeSetupPlan {
    let host_os = probe.host_os();
    let host_arch = probe.host_arch();

    // 1. Probe host linker/SDK first so Windows picks `windows-msvc` vs `windows-gnullvm`.
    let (target_triple, abi_lane, mut linker) =
        select_target_and_probe_host_linker(host_os, host_arch, probe);

    let linux_dev_libs = if host_os == HostOs::Linux {
        Some(probe_linux_dev_libs(host_arch, probe))
    } else {
        None
    };

    // 2. Probe Rust 1.100.0 in strict priority order:
    //    (a) fn64-cached Layer 2
    //    (b) rustup pinned 1.100.0
    //    (c) exact pinned 1.100.0 on PATH
    let mut mismatched_rustc = Vec::new();
    let cached_tc = probe_cached_layer2(data_dir, target_triple, host_os, probe, &mut mismatched_rustc);

    // On Windows gnullvm lane, check whether cached Layer 2 already bundles lld + minimal mingw-w64 stubs.
    if abi_lane == AbiLane::WindowsGnullvm && linker.is_none() {
        let cached_root = join_segments(
            host_os,
            data_dir,
            &["toolchains", &cached_toolchain_dir_name(target_triple)],
        );
        linker = probe_windows_gnullvm_bundled_linker(&cached_root, target_triple, host_os, probe);
    }

    let (rustup, rustup_tc) =
        probe_rustup(target_triple, abi_lane, host_os, probe, &mut mismatched_rustc);
    let detected_rustc = cached_tc
        .or(rustup_tc)
        .or_else(|| probe_path_rustc(abi_lane, host_os, probe, &mut mismatched_rustc));

    // 3. Probe Layer 1 engine independently of Layer 2.
    let layer1_engine = probe_layer1_engine(
        data_dir,
        sibling_engine_dir,
        expected_revision,
        host_os,
        probe,
    );

    // 4. Assemble missing layers, exact download totals, status, and remediation.
    let mut missing_layers = Vec::new();
    let mut remediation_steps = Vec::new();

    if linker.is_none() {
        match host_os {
            HostOs::Windows => {
                missing_layers.push(MissingLayer {
                    id: LayerId::WindowsGnullvmStubs,
                    title: "Self-contained lld linker + minimal mingw-w64 link stubs".to_owned(),
                    estimated_download_bytes: ESTIMATED_WINDOWS_GNULLVM_STUBS_BYTES,
                    reason: "MSVC Build Tools / Windows SDK not detected; selected self-contained x86_64-pc-windows-gnullvm lane (zero 6 GB Visual Studio install).".to_owned(),
                });
                remediation_steps.push(RemediationStep {
                    title: "Use self-contained Windows gnullvm linker stubs (no Visual Studio needed)".to_owned(),
                    command: None,
                    doc_url: Some("https://fn64.app/docs/windows-native-aot".to_owned()),
                    details: format!(
                        "Install the ~18 MB self-contained lld + minimal mingw-w64 link stubs alongside Layer 2 ({}), or install Visual Studio Build Tools if you prefer the windows-msvc lane.",
                        cached_toolchain_dir_name(target_triple)
                    ),
                });
            }
            HostOs::MacOs => {
                missing_layers.push(MissingLayer {
                    id: LayerId::MacosAppleClt,
                    title: "Apple Command Line Tools (clang + ld)".to_owned(),
                    estimated_download_bytes: 0,
                    reason: "Apple Command Line Tools (`xcode-select -p` + `clang`/`ld`) not detected.".to_owned(),
                });
                remediation_steps.push(RemediationStep {
                    title: "Install Apple Command Line Tools".to_owned(),
                    command: Some("xcode-select --install".to_owned()),
                    doc_url: Some("https://developer.apple.com/xcode/resources/".to_owned()),
                    details: "Required on macOS for native object linking (`clang` and `ld`).".to_owned(),
                });
            }
            HostOs::Linux => {
                missing_layers.push(MissingLayer {
                    id: LayerId::LinuxLinker,
                    title: "System C compiler and linker (cc + ld)".to_owned(),
                    estimated_download_bytes: 0,
                    reason: "No system C compiler (`cc`/`clang`/`gcc`) and linker (`ld`) found on PATH.".to_owned(),
                });
                remediation_steps.push(RemediationStep {
                    title: "Install system C compiler and linker".to_owned(),
                    command: Some("sudo apt-get install build-essential".to_owned()),
                    doc_url: Some("https://fn64.app/docs/linux-native-aot".to_owned()),
                    details: "On Fedora use `sudo dnf groupinstall 'C Development Tools and Libraries'`; on Arch use `sudo pacman -S base-devel`.".to_owned(),
                });
            }
        }
    }

    let linux_libs_ok = linux_dev_libs
        .as_ref()
        .is_none_or(|libs| libs.missing_hints.is_empty());
    if let Some(ref libs) = linux_dev_libs {
        if !libs.missing_hints.is_empty() {
            missing_layers.push(MissingLayer {
                id: LayerId::LinuxDevLibraries,
                title: "Linux audio, display, and Vulkan development libraries".to_owned(),
                estimated_download_bytes: 0,
                reason: format!("Missing Linux libraries: {}.", libs.missing_hints.join(", ")),
            });
            remediation_steps.push(RemediationStep {
                title: "Install Linux audio, display, and Vulkan libraries".to_owned(),
                command: Some(
                    "sudo apt-get install libasound2-dev libwayland-dev libx11-dev libvulkan1"
                        .to_owned(),
                ),
                doc_url: Some("https://fn64.app/docs/linux-native-aot".to_owned()),
                details: format!(
                    "Detected missing hints: {}. Install the equivalent distro packages (e.g. alsa-lib-devel / vulkan-loader on Fedora).",
                    libs.missing_hints.join(", ")
                ),
            });
        }
    }

    if detected_rustc.is_none() {
        let mismatch_note = if let Some(first) = mismatched_rustc.first() {
            format!(
                "Detected rustc {} at {}, which does not match pinned rustc {PINNED_RUSTC_VERSION}.",
                first.detected_version,
                first.path.display()
            )
        } else {
            format!("Pinned rustc {PINNED_RUSTC_VERSION} was not found in fn64 cache, rustup, or PATH.")
        };
        missing_layers.push(MissingLayer {
            id: LayerId::Layer2Toolchain,
            title: format!("Rust {PINNED_RUSTC_VERSION} Compiler Toolchain ({target_triple})"),
            estimated_download_bytes: ESTIMATED_LAYER2_TOOLCHAIN_BYTES,
            reason: mismatch_note.clone(),
        });

        if rustup.is_some() {
            let install_cmd = if abi_lane == AbiLane::WindowsGnullvm {
                format!("rustup toolchain install {PINNED_RUSTC_VERSION}-{target_triple} --profile minimal")
            } else {
                format!("rustup toolchain install {PINNED_RUSTC_VERSION} --profile minimal")
            };
            remediation_steps.push(RemediationStep {
                title: format!("Install pinned Rust {PINNED_RUSTC_VERSION} via existing rustup"),
                command: Some(install_cmd),
                doc_url: Some("https://rust-lang.github.io/rustup/concepts/toolchains.html".to_owned()),
                details: format!("{mismatch_note} Your existing rustup installation can fetch the minimal pinned toolchain directly."),
            });
        } else {
            let cached_dir = join_segments(
                host_os,
                data_dir,
                &["toolchains", &cached_toolchain_dir_name(target_triple)],
            );
            remediation_steps.push(RemediationStep {
                title: format!("Download fn64 Layer 2 Rust {PINNED_RUSTC_VERSION} toolchain ({target_triple})"),
                command: None,
                doc_url: Some("https://rustup.rs/".to_owned()),
                details: format!(
                    "Download the minimal Rust {PINNED_RUSTC_VERSION} Layer 2 pack (~75 MB) into {}, or install rustup and run `rustup toolchain install {PINNED_RUSTC_VERSION} --profile minimal`.",
                    cached_dir.display()
                ),
            });
        }
    }

    if layer1_engine.is_none() {
        let reason = match expected_revision {
            Some(rev) => format!(
                "Revision-matched Layer 1 native engine ({rev}) is not installed under {}.",
                join_segments(host_os, data_dir, &["aot-engine", rev]).display()
            ),
            None => "This build has no stamped engine revision (unstamped dev build).".to_owned(),
        };
        missing_layers.push(MissingLayer {
            id: LayerId::Layer1Engine,
            title: format!("fn64 Native AOT Engine Layer 1 ({target_triple})"),
            estimated_download_bytes: ESTIMATED_LAYER1_ENGINE_BYTES,
            reason,
        });
        let cmd = match host_os {
            HostOs::Windows => "python scripts/install-desktop-app.py",
            HostOs::MacOs | HostOs::Linux => "scripts/install-desktop-app.sh",
        };
        remediation_steps.push(RemediationStep {
            title: format!("Install revision-matched Layer 1 native engine ({target_triple})"),
            command: Some(cmd.to_owned()),
            doc_url: Some("https://fn64.app/docs/native-aot".to_owned()),
            details: format!(
                "Installs prebuilt fn64-discover, relocatable shell.jsonl, and host rlibs for {target_triple} (~38 MB)."
            ),
        });
    }

    let total_download_bytes: u64 = missing_layers
        .iter()
        .map(|layer| layer.estimated_download_bytes)
        .sum();

    let has_layer1 = layer1_engine.is_some();
    let has_toolchain = detected_rustc.is_some();
    let has_linker = linker.is_some() && linux_libs_ok;

    let status = match (has_layer1, has_toolchain, has_linker) {
        (true, true, true) => SetupStatus::Ready,
        (false, true, true) => SetupStatus::NeedsLayer1,
        (true, false, true) => SetupStatus::NeedsToolchain,
        (true, true, false) => SetupStatus::NeedsLinker,
        _ => SetupStatus::NeedsSetup,
    };

    let c_shard_compiler =
        probe_c_shard_compiler(host_os, host_arch, abi_lane, linker.as_ref(), probe);
    let default_shard_backend = if c_shard_compiler.is_some() {
        ShardBackendSelection::C
    } else {
        ShardBackendSelection::Rust
    };

    NativeSetupPlan {
        schema: SETUP_PLAN_SCHEMA.to_owned(),
        status,
        pinned_rustc_version: PINNED_RUSTC_VERSION.to_owned(),
        target_triple: target_triple.to_owned(),
        abi_lane,
        default_shard_backend,
        detected_tools: DetectedTools {
            layer1_engine,
            rustc: detected_rustc,
            rustup,
            mismatched_rustc,
            linker,
            c_shard_compiler,
            linux_dev_libs,
        },
        missing_layers,
        total_download_bytes,
        remediation_steps,
    }
}

fn select_target_and_probe_host_linker(
    host_os: HostOs,
    host_arch: HostArch,
    probe: &dyn EnvProbe,
) -> (&'static str, AbiLane, Option<DetectedLinker>) {
    match host_os {
        HostOs::Windows => {
            if let Some(msvc) = probe_windows_msvc(host_arch, probe) {
                let triple = match host_arch {
                    HostArch::X86_64 => "x86_64-pc-windows-msvc",
                    HostArch::Aarch64 => "aarch64-pc-windows-msvc",
                };
                (triple, AbiLane::WindowsMsvc, Some(msvc))
            } else {
                let triple = match host_arch {
                    HostArch::X86_64 => "x86_64-pc-windows-gnullvm",
                    HostArch::Aarch64 => "aarch64-pc-windows-gnullvm",
                };
                (triple, AbiLane::WindowsGnullvm, None)
            }
        }
        HostOs::MacOs => {
            let lane = match host_arch {
                HostArch::Aarch64 => AbiLane::Aarch64AppleDarwin,
                HostArch::X86_64 => AbiLane::X86_64AppleDarwin,
            };
            let linker = probe_macos_clt(probe);
            (lane.as_str(), lane, linker)
        }
        HostOs::Linux => {
            let lane = match host_arch {
                HostArch::Aarch64 => AbiLane::Aarch64UnknownLinuxGnu,
                HostArch::X86_64 => AbiLane::X86_64UnknownLinuxGnu,
            };
            let linker = probe_linux_linker(probe);
            (lane.as_str(), lane, linker)
        }
    }
}

fn probe_cached_layer2(
    data_dir: &Path,
    target_triple: &str,
    host_os: HostOs,
    probe: &dyn EnvProbe,
    mismatched: &mut Vec<MismatchedRustc>,
) -> Option<DetectedToolchain> {
    let bin_dir = join_segments(
        host_os,
        data_dir,
        &["toolchains", &cached_toolchain_dir_name(target_triple), "bin"],
    );
    let rustc_path = join_segments(host_os, &bin_dir, &[exe_name(host_os, "rustc")]);
    if !probe.is_file(&rustc_path) {
        return None;
    }
    let out = probe.run_command(&rustc_path, &["--version"])?;
    if !out.success {
        return None;
    }
    let trimmed = out.stdout.trim().to_owned();
    let version = parse_rustc_version(&trimmed)?;
    if is_exact_pinned_rustc_version(&version) {
        Some(DetectedToolchain {
            source: ToolchainSource::Fn64CachedLayer2,
            rustc_path,
            bin_dir,
            version,
            version_output: trimmed,
        })
    } else {
        mismatched.push(MismatchedRustc {
            source: "fn64_cached_layer2".to_owned(),
            path: rustc_path,
            detected_version: version,
            version_output: trimmed,
            required_version: PINNED_RUSTC_VERSION.to_owned(),
        });
        None
    }
}

fn find_rustup_binary(host_os: HostOs, probe: &dyn EnvProbe) -> Option<PathBuf> {
    let name = exe_name(host_os, "rustup");
    for dir in probe.path_dirs() {
        let candidate = join_segments(host_os, &dir, &[name]);
        if probe.is_file(&candidate) {
            return Some(candidate);
        }
    }
    if let Some(cargo_home) = probe.env_var("CARGO_HOME") {
        let candidate = join_segments(host_os, Path::new(&cargo_home), &["bin", name]);
        if probe.is_file(&candidate) {
            return Some(candidate);
        }
    }
    let home_key = if host_os == HostOs::Windows {
        "USERPROFILE"
    } else {
        "HOME"
    };
    if let Some(home) = probe.env_var(home_key) {
        let candidate = join_segments(host_os, Path::new(&home), &[".cargo", "bin", name]);
        if probe.is_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn rustup_toolchain_matches_target(tc: &str, target_triple: &str, abi_lane: AbiLane) -> bool {
    let pinned_prefix = format!("{PINNED_RUSTC_VERSION}-");
    let exact_for_target = format!("{PINNED_RUSTC_VERSION}-{target_triple}");
    if tc == exact_for_target {
        return true;
    }
    if abi_lane == AbiLane::WindowsGnullvm {
        return tc.starts_with(&pinned_prefix) && tc.contains("gnullvm");
    }
    tc == PINNED_RUSTC_VERSION || tc.starts_with(&pinned_prefix)
}

fn probe_rustup(
    target_triple: &str,
    abi_lane: AbiLane,
    host_os: HostOs,
    probe: &dyn EnvProbe,
    mismatched: &mut Vec<MismatchedRustc>,
) -> (Option<DetectedRustup>, Option<DetectedToolchain>) {
    let Some(rustup_path) = find_rustup_binary(host_os, probe) else {
        return (None, None);
    };

    let version = probe
        .run_command(&rustup_path, &["--version"])
        .filter(|o| o.success)
        .and_then(|o| o.stdout.lines().next().map(|l| l.trim().to_owned()))
        .filter(|s| !s.is_empty());

    let installed_toolchains: Vec<String> = probe
        .run_command(&rustup_path, &["toolchain", "list"])
        .filter(|o| o.success)
        .map(|o| {
            o.stdout
                .lines()
                .filter_map(|line| line.split_whitespace().next())
                .filter(|token| !token.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let exact_for_target = format!("{PINNED_RUSTC_VERSION}-{target_triple}");
    let matched_tc = installed_toolchains
        .iter()
        .find(|tc| tc.as_str() == exact_for_target)
        .or_else(|| {
            installed_toolchains
                .iter()
                .find(|tc| rustup_toolchain_matches_target(tc, target_triple, abi_lane))
        })
        .cloned();

    let mut verified_toolchain = None;
    if let Some(ref tc_name) = matched_tc {
        if let Some(which_out) = probe
            .run_command(&rustup_path, &["which", "--toolchain", tc_name, "rustc"])
            .filter(|o| o.success)
        {
            let rustc_str = which_out.stdout.trim();
            if !rustc_str.is_empty() {
                let rustc_path = PathBuf::from(rustc_str);
                if probe.is_file(&rustc_path) {
                    if let Some(ver_out) = probe
                        .run_command(&rustc_path, &["--version"])
                        .filter(|o| o.success)
                    {
                        let trimmed = ver_out.stdout.trim().to_owned();
                        if let Some(parsed) = parse_rustc_version(&trimmed) {
                            if is_exact_pinned_rustc_version(&parsed) {
                                let bin_dir = parent_dir_for_os(host_os, &rustc_path);
                                verified_toolchain = Some(DetectedToolchain {
                                    source: ToolchainSource::RustupPinned,
                                    rustc_path,
                                    bin_dir,
                                    version: parsed,
                                    version_output: trimmed,
                                });
                            } else {
                                mismatched.push(MismatchedRustc {
                                    source: format!("rustup:{tc_name}"),
                                    path: rustc_path,
                                    detected_version: parsed,
                                    version_output: trimmed,
                                    required_version: PINNED_RUSTC_VERSION.to_owned(),
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    let info = DetectedRustup {
        path: rustup_path,
        version,
        has_pinned_toolchain: verified_toolchain.is_some(),
        installed_toolchains,
    };
    (Some(info), verified_toolchain)
}

fn probe_path_rustc(
    abi_lane: AbiLane,
    host_os: HostOs,
    probe: &dyn EnvProbe,
    mismatched: &mut Vec<MismatchedRustc>,
) -> Option<DetectedToolchain> {
    let rustc_name = exe_name(host_os, "rustc");
    for dir in probe.path_dirs() {
        let candidate = join_segments(host_os, &dir, &[rustc_name]);
        if !probe.is_file(&candidate) {
            continue;
        }
        let Some(out) = probe
            .run_command(&candidate, &["--version"])
            .filter(|o| o.success)
        else {
            continue;
        };
        let trimmed = out.stdout.trim().to_owned();
        let Some(version) = parse_rustc_version(&trimmed) else {
            continue;
        };
        if !is_exact_pinned_rustc_version(&version) {
            mismatched.push(MismatchedRustc {
                source: "path".to_owned(),
                path: candidate,
                detected_version: version,
                version_output: trimmed,
                required_version: PINNED_RUSTC_VERSION.to_owned(),
            });
            continue;
        }
        // On Windows without MSVC (`windows-gnullvm`), do not silently accept a
        // generic PATH rustc unless its host triple is gnullvm (checked via `-vV`).
        if abi_lane == AbiLane::WindowsGnullvm {
            let is_gnullvm = probe
                .run_command(&candidate, &["-vV"])
                .filter(|o| o.success)
                .is_some_and(|o| o.stdout.contains("gnullvm"));
            if !is_gnullvm {
                continue;
            }
        }
        return Some(DetectedToolchain {
            source: ToolchainSource::PathPinned,
            rustc_path: candidate,
            bin_dir: dir,
            version,
            version_output: trimmed,
        });
    }
    None
}

fn probe_windows_msvc(host_arch: HostArch, probe: &dyn EnvProbe) -> Option<DetectedLinker> {
    let link_exe = find_windows_msvc_link_exe(host_arch, probe)?;
    let ucrt_lib = find_windows_sdk_ucrt_lib(host_arch, probe)?;
    let details = format!(
        "MSVC link.exe ({}) + Windows SDK ucrt.lib ({})",
        link_exe.display(),
        ucrt_lib.display()
    );
    Some(DetectedLinker {
        kind: LinkerKind::WindowsMsvc,
        path: Some(link_exe),
        sdk_path: Some(ucrt_lib),
        details,
    })
}

fn find_windows_msvc_link_exe(host_arch: HostArch, probe: &dyn EnvProbe) -> Option<PathBuf> {
    let (component, host_sub, target_sub) = match host_arch {
        HostArch::X86_64 => (
            "Microsoft.VisualStudio.Component.VC.Tools.x86.x64",
            "Hostx64",
            "x64",
        ),
        HostArch::Aarch64 => (
            "Microsoft.VisualStudio.Component.VC.Tools.ARM64",
            "Hostarm64",
            "arm64",
        ),
    };

    // 1. Query vswhere.exe in standard Visual Studio Installer directories.
    let mut vswhere_candidates = Vec::new();
    for env_key in ["ProgramFiles(x86)", "ProgramFiles"] {
        if let Some(root) = probe.env_var(env_key) {
            vswhere_candidates.push(join_segments(
                HostOs::Windows,
                Path::new(&root),
                &["Microsoft Visual Studio", "Installer", "vswhere.exe"],
            ));
        }
    }
    vswhere_candidates.push(PathBuf::from(
        r"C:\Program Files (x86)\Microsoft Visual Studio\Installer\vswhere.exe",
    ));

    for vswhere in vswhere_candidates {
        if !probe.is_file(&vswhere) {
            continue;
        }
        let Some(out) = probe
            .run_command(
                &vswhere,
                &[
                    "-latest",
                    "-products",
                    "*",
                    "-requires",
                    component,
                    "-property",
                    "installationPath",
                ],
            )
            .filter(|o| o.success)
        else {
            continue;
        };
        let install_path = out.stdout.trim();
        if install_path.is_empty() {
            continue;
        }
        let msvc_root = join_segments(
            HostOs::Windows,
            Path::new(install_path),
            &["VC", "Tools", "MSVC"],
        );
        let mut versions = probe.read_dir_names(&msvc_root);
        versions.sort();
        for ver in versions.into_iter().rev() {
            let link = join_segments(
                HostOs::Windows,
                &msvc_root,
                &[&ver, "bin", host_sub, target_sub, "link.exe"],
            );
            if probe.is_file(&link) {
                return Some(link);
            }
        }
    }

    // 2. Check VCToolsInstallDir environment variable (Developer Command Prompt).
    if let Some(vc_dir) = probe.env_var("VCToolsInstallDir") {
        let link = join_segments(
            HostOs::Windows,
            Path::new(&vc_dir),
            &["bin", host_sub, target_sub, "link.exe"],
        );
        if probe.is_file(&link) {
            return Some(link);
        }
    }

    // 3. Check PATH for Microsoft link.exe (filtering out GNU coreutils `link.exe`).
    for dir in probe.path_dirs() {
        let candidate = join_segments(HostOs::Windows, &dir, &["link.exe"]);
        if !probe.is_file(&candidate) {
            continue;
        }
        let path_lower = candidate.to_string_lossy().to_ascii_lowercase();
        if path_lower.contains("msvc") || path_lower.contains(r"\vc\") {
            return Some(candidate);
        }
        if let Some(out) = probe.run_command(&candidate, &[]) {
            if out.stdout.contains("Microsoft") || out.stderr.contains("Microsoft") {
                return Some(candidate);
            }
        }
    }

    None
}

fn find_windows_sdk_ucrt_lib(host_arch: HostArch, probe: &dyn EnvProbe) -> Option<PathBuf> {
    let arch_dir = match host_arch {
        HostArch::X86_64 => "x64",
        HostArch::Aarch64 => "arm64",
    };

    // 1. Check explicit WindowsSdkDir + WindowsSDKVersion env vars.
    if let (Some(sdk_dir), Some(sdk_ver)) = (
        probe.env_var("WindowsSdkDir"),
        probe.env_var("WindowsSDKVersion"),
    ) {
        let ver = sdk_ver.trim_end_matches(['\\', '/']);
        if !ver.is_empty() {
            let ucrt = join_segments(
                HostOs::Windows,
                Path::new(&sdk_dir),
                &["Lib", ver, "ucrt", arch_dir, "ucrt.lib"],
            );
            if probe.is_file(&ucrt) {
                return Some(ucrt);
            }
        }
    }

    // 2. Check standard Windows Kits\10\Lib directories.
    let mut kits_roots = Vec::new();
    for env_key in ["ProgramFiles(x86)", "ProgramFiles"] {
        if let Some(root) = probe.env_var(env_key) {
            kits_roots.push(join_segments(
                HostOs::Windows,
                Path::new(&root),
                &["Windows Kits", "10", "Lib"],
            ));
        }
    }
    kits_roots.push(PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\Lib"));

    for lib_root in kits_roots {
        if !probe.is_dir(&lib_root) {
            continue;
        }
        let mut versions = probe.read_dir_names(&lib_root);
        versions.sort();
        for ver in versions.into_iter().rev() {
            let ucrt = join_segments(HostOs::Windows, &lib_root, &[&ver, "ucrt", arch_dir, "ucrt.lib"]);
            if probe.is_file(&ucrt) {
                return Some(ucrt);
            }
        }
    }

    // 3. Check LIB environment variable entries.
    if let Some(lib_env) = probe.env_var("LIB") {
        for entry in lib_env.split(';').filter(|s| !s.trim().is_empty()) {
            let ucrt = join_segments(HostOs::Windows, Path::new(entry.trim()), &["ucrt.lib"]);
            if probe.is_file(&ucrt) {
                return Some(ucrt);
            }
        }
    }

    None
}

fn probe_windows_gnullvm_bundled_linker(
    cached_root: &Path,
    target_triple: &str,
    host_os: HostOs,
    probe: &dyn EnvProbe,
) -> Option<DetectedLinker> {
    let lld_candidates = [
        join_segments(
            host_os,
            cached_root,
            &["lib", "rustlib", target_triple, "bin", "rust-lld.exe"],
        ),
        join_segments(host_os, cached_root, &["bin", "rust-lld.exe"]),
        join_segments(host_os, cached_root, &["bin", "lld.exe"]),
        join_segments(
            host_os,
            cached_root,
            &["lib", "rustlib", target_triple, "bin", "gcc-ld", "ld.lld.exe"],
        ),
    ];
    let lld = lld_candidates.into_iter().find(|p| probe.is_file(p))?;

    let self_contained_dir = join_segments(
        host_os,
        cached_root,
        &["lib", "rustlib", target_triple, "lib", "self-contained"],
    );
    let stub = join_segments(host_os, &self_contained_dir, &["crt2.o"]);
    if !probe.is_file(&stub) {
        return None;
    }

    // `rustc -C link-self-contained=yes` searches `lib/rustlib/<triple>/lib/self-contained/`
    // (NOT `<sysroot>/mingw-w64/lib`), so every required Win32 `.a` import stub must live there.
    let all_win32_stubs_present = WINDOWS_GNULLVM_REQUIRED_WIN32_STUBS
        .iter()
        .all(|name| probe.is_file(&join_segments(host_os, &self_contained_dir, &[name])));
    if !all_win32_stubs_present {
        return None;
    }

    Some(DetectedLinker {
        kind: LinkerKind::WindowsGnullvmBundled,
        path: Some(lld.clone()),
        sdk_path: Some(stub.clone()),
        details: format!(
            "Self-contained gnullvm lld ({}) + mingw-w64 stubs ({})",
            lld.display(),
            stub.display()
        ),
    })
}

fn probe_macos_clt(probe: &dyn EnvProbe) -> Option<DetectedLinker> {
    let xcode_select = if probe.is_file(Path::new("/usr/bin/xcode-select")) {
        PathBuf::from("/usr/bin/xcode-select")
    } else {
        find_on_path(HostOs::MacOs, "xcode-select", probe)?
    };
    let out = probe
        .run_command(&xcode_select, &["-p"])
        .filter(|o| o.success)?;
    let clt_dir = PathBuf::from(out.stdout.trim());
    if clt_dir.as_os_str().is_empty() || !probe.is_dir(&clt_dir) {
        return None;
    }

    let clang_candidates = [
        join_segments(HostOs::MacOs, &clt_dir, &["usr", "bin", "clang"]),
        join_segments(
            HostOs::MacOs,
            &clt_dir,
            &["Toolchains", "XcodeDefault.xctoolchain", "usr", "bin", "clang"],
        ),
        PathBuf::from("/usr/bin/clang"),
    ];
    let ld_candidates = [
        join_segments(HostOs::MacOs, &clt_dir, &["usr", "bin", "ld"]),
        join_segments(
            HostOs::MacOs,
            &clt_dir,
            &["Toolchains", "XcodeDefault.xctoolchain", "usr", "bin", "ld"],
        ),
        PathBuf::from("/usr/bin/ld"),
    ];
    let clang = clang_candidates.into_iter().find(|p| probe.is_file(p))?;
    let ld = ld_candidates.into_iter().find(|p| probe.is_file(p))?;

    Some(DetectedLinker {
        kind: LinkerKind::MacosAppleClt,
        path: Some(clang.clone()),
        sdk_path: Some(clt_dir.clone()),
        details: format!(
            "Apple CLT at {} (clang={}, ld={})",
            clt_dir.display(),
            clang.display(),
            ld.display()
        ),
    })
}

fn probe_linux_linker(probe: &dyn EnvProbe) -> Option<DetectedLinker> {
    let cc = probe
        .env_var("CC")
        .filter(|s| !s.trim().is_empty())
        .and_then(|val| {
            let p = PathBuf::from(&val);
            if probe.is_file(&p) {
                Some(p)
            } else {
                find_on_path(HostOs::Linux, &val, probe)
            }
        })
        .or_else(|| find_on_path(HostOs::Linux, "cc", probe))
        .or_else(|| find_on_path(HostOs::Linux, "clang", probe))
        .or_else(|| find_on_path(HostOs::Linux, "gcc", probe))
        .or_else(|| {
            ["/usr/bin/cc", "/usr/bin/clang", "/usr/bin/gcc"]
                .into_iter()
                .map(PathBuf::from)
                .find(|p| probe.is_file(p))
        })?;

    let ld = find_on_path(HostOs::Linux, "ld", probe)
        .or_else(|| find_on_path(HostOs::Linux, "ld.lld", probe))
        .or_else(|| find_on_path(HostOs::Linux, "ld.bfd", probe))
        .or_else(|| {
            ["/usr/bin/ld", "/usr/bin/ld.lld", "/usr/bin/ld.bfd"]
                .into_iter()
                .map(PathBuf::from)
                .find(|p| probe.is_file(p))
        })?;

    Some(DetectedLinker {
        kind: LinkerKind::LinuxSystemCc,
        path: Some(cc.clone()),
        sdk_path: Some(ld.clone()),
        details: format!("System C compiler ({}) + linker ({})", cc.display(), ld.display()),
    })
}

fn probe_linux_dev_libs(host_arch: HostArch, probe: &dyn EnvProbe) -> LinuxDevLibraries {
    let pkg_config = find_on_path(HostOs::Linux, "pkg-config", probe)
        .or_else(|| {
            let p = PathBuf::from("/usr/bin/pkg-config");
            probe.is_file(&p).then_some(p)
        });
    let pkg_exists = |name: &str| -> bool {
        pkg_config.as_ref().is_some_and(|bin| {
            probe
                .run_command(bin, &["--exists", name])
                .is_some_and(|o| o.success)
        })
    };

    let multiarch = match host_arch {
        HostArch::X86_64 => "x86_64-linux-gnu",
        HostArch::Aarch64 => "aarch64-linux-gnu",
    };
    let lib_dirs = [
        format!("/usr/lib/{multiarch}"),
        "/usr/lib64".to_owned(),
        "/usr/lib".to_owned(),
        "/lib64".to_owned(),
        format!("/lib/{multiarch}"),
    ];
    let has_any_lib = |names: &[&str]| -> bool {
        lib_dirs.iter().any(|dir| {
            names
                .iter()
                .any(|name| probe.is_file(&PathBuf::from(dir).join(name)))
        })
    };

    let libasound_present = pkg_exists("alsa")
        || probe.is_file(Path::new("/usr/include/alsa/asoundlib.h"))
        || has_any_lib(&["libasound.so", "libasound.so.2"]);

    let wayland_or_x11_present = pkg_exists("wayland-client")
        || pkg_exists("x11")
        || has_any_lib(&[
            "libwayland-client.so",
            "libwayland-client.so.0",
            "libX11.so",
            "libX11.so.6",
        ]);

    let vulkan_loader_present =
        pkg_exists("vulkan") || has_any_lib(&["libvulkan.so", "libvulkan.so.1"]);

    let mut missing_hints = Vec::new();
    if !libasound_present {
        missing_hints.push("libasound (ALSA audio: libasound2-dev / alsa-lib-devel)".to_owned());
    }
    if !wayland_or_x11_present {
        missing_hints.push("Wayland/X11 client libs (libwayland-dev / libx11-dev)".to_owned());
    }
    if !vulkan_loader_present {
        missing_hints.push("Vulkan loader (libvulkan1 / vulkan-loader)".to_owned());
    }

    LinuxDevLibraries {
        libasound_present,
        wayland_or_x11_present,
        vulkan_loader_present,
        missing_hints,
    }
}

fn probe_layer1_engine(
    data_dir: &Path,
    sibling_engine_dir: Option<&Path>,
    expected_revision: Option<&str>,
    host_os: HostOs,
    probe: &dyn EnvProbe,
) -> Option<DetectedLayer1Engine> {
    let revision = expected_revision.filter(|r| !r.is_empty())?;
    let mut candidates = vec![join_segments(host_os, data_dir, &["aot-engine", revision])];
    if let Some(sibling) = sibling_engine_dir {
        candidates.push(sibling.to_path_buf());
    }
    for dir in candidates {
        if verify_layer1_manifest_in(&dir, revision, host_os, probe) {
            return Some(DetectedLayer1Engine {
                revision: revision.to_owned(),
                engine_dir: dir,
            });
        }
    }
    None
}

#[derive(serde::Deserialize)]
struct Layer1Header {
    #[serde(default)]
    schema: Option<String>,
    revision: String,
    #[serde(default)]
    discover_bin: Option<String>,
    #[serde(default)]
    shell_jsonl: Option<String>,
    #[serde(default)]
    rlib_dir: Option<String>,
}

fn verify_layer1_manifest_in(
    engine_dir: &Path,
    expected_revision: &str,
    host_os: HostOs,
    probe: &dyn EnvProbe,
) -> bool {
    let manifest_path = join_segments(host_os, engine_dir, &[ENGINE_MANIFEST]);
    let Some(raw_text) = probe.read_to_string(&manifest_path) else {
        return false;
    };
    let Ok(header) = serde_json::from_str::<Layer1Header>(&raw_text) else {
        return false;
    };
    if header.revision != expected_revision {
        return false;
    }
    match header.schema.as_deref() {
        None => {
            let discover = join_segments(
                host_os,
                engine_dir,
                &[exe_name(host_os, "fn64-discover")],
            );
            let shell = join_segments(host_os, engine_dir, &[HOST_RECORDS]);
            probe.is_file(&discover) && probe.is_file(&shell)
        }
        Some(ENGINE_MANIFEST_SCHEMA_V2) => {
            let (Some(d), Some(s), Some(r)) = (
                header.discover_bin.as_deref(),
                header.shell_jsonl.as_deref(),
                header.rlib_dir.as_deref(),
            ) else {
                return false;
            };
            let Ok(discover) = engine_manifest::resolve_engine_relative_path(engine_dir, "discover_bin", d) else {
                return false;
            };
            let Ok(shell) = engine_manifest::resolve_engine_relative_path(engine_dir, "shell_jsonl", s) else {
                return false;
            };
            let Ok(rlib) = engine_manifest::resolve_engine_relative_path(engine_dir, "rlib_dir", r) else {
                return false;
            };
            probe.is_file(&discover) && probe.is_file(&shell) && probe.is_dir(&rlib)
        }
        Some(_) => false,
    }
}

fn find_on_path(host_os: HostOs, name: &str, probe: &dyn EnvProbe) -> Option<PathBuf> {
    let bin = exe_name(host_os, name);
    for dir in probe.path_dirs() {
        let candidate = join_segments(host_os, &dir, &[bin]);
        if probe.is_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Freestanding C99 probe mirroring `fn64-discover`'s `c_object.rs` so `doctor`
/// and `setup_plan` only advertise C shards when the host compiler actually
/// compiles C99 freestanding shards for the host architecture.
const C_SHARD_SMOKE_SOURCE: &str = r#"
#include <stdint.h>
typedef struct { uint64_t value; uint32_t dest, kind; } fn64_probe_effect;
static inline __attribute__((always_inline)) uint32_t fn64_probe_load(const uint8_t *p) {
    uint32_t v;
    __builtin_memcpy(&v, p, 4);
    return v;
}
static __attribute__((noinline)) fn64_probe_effect fn64_probe_fn(const uint8_t *p) {
    if (!p) __builtin_trap();
    return (fn64_probe_effect){ fn64_probe_load(p), 0, 0 };
}
uint64_t fn64_probe_entry(const uint8_t *p) {
    return fn64_probe_fn(p).value;
}
"#;

fn c_shard_flag_candidates(
    host_os: HostOs,
    host_arch: HostArch,
    abi_lane: AbiLane,
    flavor: CShardCompilerFlavor,
) -> Vec<Vec<String>> {
    let arch = match host_arch {
        HostArch::X86_64 => "x86_64",
        HostArch::Aarch64 => "aarch64",
    };
    let unix_clang = [
        "-std=c99",
        "-O2",
        "-ffreestanding",
        "-funwind-tables",
        "--no-default-config",
        "-c",
    ];
    let unix_no_cfg = ["-std=c99", "-O2", "-ffreestanding", "-funwind-tables", "-c"];
    match (host_os, abi_lane, flavor) {
        (HostOs::MacOs | HostOs::Linux, _, CShardCompilerFlavor::Clang) => vec![
            unix_clang.iter().map(|&s| s.to_owned()).collect(),
            unix_no_cfg.iter().map(|&s| s.to_owned()).collect(),
        ],
        (HostOs::Linux, _, CShardCompilerFlavor::Gcc) => {
            vec![unix_no_cfg.iter().map(|&s| s.to_owned()).collect()]
        }
        (HostOs::Windows, AbiLane::WindowsMsvc, CShardCompilerFlavor::Clang) => {
            let triple = format!("--target={arch}-pc-windows-msvc");
            let mut primary = vec![triple.clone()];
            primary.extend(unix_clang.iter().map(|&s| s.to_owned()));
            let mut fallback = vec![triple];
            fallback.extend(unix_no_cfg.iter().map(|&s| s.to_owned()));
            vec![primary, fallback]
        }
        (HostOs::Windows, AbiLane::WindowsMsvc, CShardCompilerFlavor::ClangCl) => {
            let triple = format!("--target={arch}-pc-windows-msvc");
            vec![
                vec![
                    triple.clone(),
                    "/clang:-std=c99".to_owned(),
                    "/O2".to_owned(),
                    "/clang:-ffreestanding".to_owned(),
                    "/clang:-funwind-tables".to_owned(),
                    "/clang:--no-default-config".to_owned(),
                    "/c".to_owned(),
                ],
                vec![
                    triple,
                    "/clang:-std=c99".to_owned(),
                    "/O2".to_owned(),
                    "/clang:-ffreestanding".to_owned(),
                    "/clang:-funwind-tables".to_owned(),
                    "/c".to_owned(),
                ],
            ]
        }
        (HostOs::Windows, AbiLane::WindowsGnullvm, CShardCompilerFlavor::Clang) => {
            let triple = format!("--target={arch}-pc-windows-gnu");
            let mut primary = vec![triple.clone()];
            primary.extend(unix_clang.iter().map(|&s| s.to_owned()));
            let mut fallback = vec![triple];
            fallback.extend(unix_no_cfg.iter().map(|&s| s.to_owned()));
            vec![primary, fallback]
        }
        _ => Vec::new(),
    }
}

fn c_shard_object_matches_host(host_os: HostOs, host_arch: HostArch, bytes: &[u8]) -> bool {
    match host_os {
        HostOs::MacOs => {
            if bytes.len() < 8 {
                return false;
            }
            let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            if magic != 0xfeed_facf {
                return false;
            }
            let cputype = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
            match host_arch {
                HostArch::Aarch64 => cputype == 0x0100_000c,
                HostArch::X86_64 => cputype == 0x0100_0007,
            }
        }
        HostOs::Linux => {
            if bytes.len() < 20 {
                return false;
            }
            if &bytes[..4] != b"\x7fELF" || bytes[4] != 2 || bytes[5] != 1 {
                return false;
            }
            let machine = u16::from_le_bytes([bytes[18], bytes[19]]);
            match host_arch {
                HostArch::X86_64 => machine == 0x003e,
                HostArch::Aarch64 => machine == 0x00b7,
            }
        }
        HostOs::Windows => {
            if bytes.len() < 2 {
                return false;
            }
            let machine = u16::from_le_bytes([bytes[0], bytes[1]]);
            match host_arch {
                HostArch::X86_64 => machine == 0x8664,
                HostArch::Aarch64 => machine == 0xaa64,
            }
        }
    }
}

fn verify_c_shard_candidate(
    host_os: HostOs,
    host_arch: HostArch,
    abi_lane: AbiLane,
    flavor: CShardCompilerFlavor,
    path: &Path,
    probe: &dyn EnvProbe,
) -> bool {
    let clang_cl_style = flavor == CShardCompilerFlavor::ClangCl;
    for flags in c_shard_flag_candidates(host_os, host_arch, abi_lane, flavor) {
        if let Some(bytes) = probe.compile_c_probe(path, &flags, clang_cl_style, C_SHARD_SMOKE_SOURCE)
        {
            if c_shard_object_matches_host(host_os, host_arch, &bytes) {
                return true;
            }
        }
    }
    false
}

fn probe_c_shard_compiler(
    host_os: HostOs,
    host_arch: HostArch,
    abi_lane: AbiLane,
    linker: Option<&DetectedLinker>,
    probe: &dyn EnvProbe,
) -> Option<DetectedCShardCompiler> {
    match host_os {
        HostOs::MacOs => {
            // Never accept the `/usr/bin/clang` shim when Apple CLT is absent.
            let mut candidates = Vec::new();
            if let Some(clt_clang) = linker
                .filter(|l| l.kind == LinkerKind::MacosAppleClt)
                .and_then(|l| l.path.clone())
            {
                candidates.push(clt_clang);
            }
            if let Some(path_clang) = find_on_path(HostOs::MacOs, "clang", probe) {
                if path_clang != Path::new("/usr/bin/clang") && !candidates.contains(&path_clang) {
                    candidates.push(path_clang);
                }
            }
            for clang in candidates {
                let Some(out) = probe.run_command(&clang, &["--version"]).filter(|o| o.success)
                else {
                    continue;
                };
                let combined = format!("{}\n{}", out.stdout, out.stderr).to_ascii_lowercase();
                if !combined.contains("clang") {
                    continue;
                }
                if verify_c_shard_candidate(
                    host_os,
                    host_arch,
                    abi_lane,
                    CShardCompilerFlavor::Clang,
                    &clang,
                    probe,
                ) {
                    return Some(DetectedCShardCompiler {
                        flavor: CShardCompilerFlavor::Clang,
                        details: format!("Apple CLT / Clang C-shard compiler ({})", clang.display()),
                        path: clang,
                    });
                }
            }
            None
        }
        HostOs::Linux => {
            let candidates = [
                find_on_path(HostOs::Linux, "clang", probe),
                find_on_path(HostOs::Linux, "cc", probe),
                find_on_path(HostOs::Linux, "gcc", probe),
                Some(PathBuf::from("/usr/bin/clang")).filter(|p| probe.is_file(p)),
                Some(PathBuf::from("/usr/bin/cc")).filter(|p| probe.is_file(p)),
                Some(PathBuf::from("/usr/bin/gcc")).filter(|p| probe.is_file(p)),
            ];
            let mut seen = Vec::new();
            for candidate in candidates.into_iter().flatten() {
                if seen.contains(&candidate) {
                    continue;
                }
                seen.push(candidate.clone());
                let Some(out) = probe
                    .run_command(&candidate, &["--version"])
                    .filter(|o| o.success)
                else {
                    continue;
                };
                let combined = format!("{}\n{}", out.stdout, out.stderr).to_ascii_lowercase();
                let flavor = if combined.contains("clang") {
                    CShardCompilerFlavor::Clang
                } else if combined.contains("gcc") || combined.contains("free software foundation")
                {
                    CShardCompilerFlavor::Gcc
                } else {
                    continue;
                };
                if verify_c_shard_candidate(host_os, host_arch, abi_lane, flavor, &candidate, probe)
                {
                    let label = match flavor {
                        CShardCompilerFlavor::Clang => "Linux Clang C-shard compiler",
                        CShardCompilerFlavor::Gcc => "Linux GCC C-shard compiler",
                        CShardCompilerFlavor::ClangCl => unreachable!(),
                    };
                    return Some(DetectedCShardCompiler {
                        flavor,
                        details: format!("{label} ({})", candidate.display()),
                        path: candidate,
                    });
                }
            }
            None
        }
        HostOs::Windows => {
            // Never select MSVC `cl.exe` for C shards; only accept smoke-verified
            // `clang.exe` (MSVC or gnullvm) or `clang-cl.exe` (MSVC only).
            if let Some(clang) = find_on_path(HostOs::Windows, "clang", probe) {
                let version_ok = probe
                    .run_command(&clang, &["--version"])
                    .filter(|o| o.success)
                    .is_some_and(|o| {
                        format!("{}\n{}", o.stdout, o.stderr)
                            .to_ascii_lowercase()
                            .contains("clang")
                    });
                if version_ok
                    && verify_c_shard_candidate(
                        host_os,
                        host_arch,
                        abi_lane,
                        CShardCompilerFlavor::Clang,
                        &clang,
                        probe,
                    )
                {
                    return Some(DetectedCShardCompiler {
                        flavor: CShardCompilerFlavor::Clang,
                        details: format!(
                            "Windows Clang C-shard compiler ({}, lane={})",
                            clang.display(),
                            abi_lane.as_str()
                        ),
                        path: clang,
                    });
                }
            }
            if abi_lane == AbiLane::WindowsMsvc {
                if let Some(clang_cl) = find_on_path(HostOs::Windows, "clang-cl", probe) {
                    let version_ok = probe
                        .run_command(&clang_cl, &["--version"])
                        .filter(|o| o.success)
                        .is_some_and(|o| {
                            format!("{}\n{}", o.stdout, o.stderr)
                                .to_ascii_lowercase()
                                .contains("clang")
                        });
                    if version_ok
                        && verify_c_shard_candidate(
                            host_os,
                            host_arch,
                            abi_lane,
                            CShardCompilerFlavor::ClangCl,
                            &clang_cl,
                            probe,
                        )
                    {
                        return Some(DetectedCShardCompiler {
                            flavor: CShardCompilerFlavor::ClangCl,
                            details: format!(
                                "Windows clang-cl C-shard compiler ({}, lane={})",
                                clang_cl.display(),
                                abi_lane.as_str()
                            ),
                            path: clang_cl,
                        });
                    }
                }
            }
            None
        }
    }
}

fn exe_name(host_os: HostOs, base: &str) -> &'static str {
    match (host_os, base) {
        (HostOs::Windows, "rustc") => "rustc.exe",
        (HostOs::Windows, "rustup") => "rustup.exe",
        (HostOs::Windows, "fn64-discover") => "fn64-discover.exe",
        (HostOs::Windows, "link") => "link.exe",
        (HostOs::Windows, "clang") => "clang.exe",
        (HostOs::Windows, "clang-cl") => "clang-cl.exe",
        (_, "rustc") => "rustc",
        (_, "rustup") => "rustup",
        (_, "fn64-discover") => "fn64-discover",
        (_, "xcode-select") => "xcode-select",
        (_, "cc") => "cc",
        (_, "clang") => "clang",
        (_, "gcc") => "gcc",
        (_, "ld") => "ld",
        (_, "ld.lld") => "ld.lld",
        (_, "ld.bfd") => "ld.bfd",
        (_, "pkg-config") => "pkg-config",
        _ => "rustc",
    }
}

fn join_segments(host_os: HostOs, base: &Path, segments: &[&str]) -> PathBuf {
    if host_os == HostOs::Windows && !cfg!(windows) {
        let mut out = base.to_string_lossy().into_owned();
        for seg in segments {
            if !out.ends_with(['\\', '/']) && !out.is_empty() {
                out.push('\\');
            }
            out.push_str(seg);
        }
        return PathBuf::from(out);
    }
    let mut path = base.to_path_buf();
    for seg in segments {
        path.push(seg);
    }
    path
}

fn parent_dir_for_os(host_os: HostOs, path: &Path) -> PathBuf {
    if host_os == HostOs::Windows && !cfg!(windows) {
        let s = path.to_string_lossy();
        if let Some(idx) = s.rfind(['\\', '/']) {
            return PathBuf::from(&s[..idx]);
        }
    }
    path.parent().map(Path::to_path_buf).unwrap_or_default()
}

#[cfg(test)]
pub(super) mod test_support {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    /// Pure in-memory `EnvProbe` mock supporting Windows, macOS, and Linux
    /// personas deterministically on any test host with zero filesystem or network I/O.
    pub(crate) struct MockProbe {
        pub host_os: HostOs,
        pub host_arch: HostArch,
        pub env: BTreeMap<String, String>,
        pub path_dirs: Vec<PathBuf>,
        pub files: BTreeMap<String, String>,
        pub dirs: BTreeSet<String>,
        pub dir_entries: BTreeMap<String, Vec<String>>,
        pub commands: BTreeMap<(String, Vec<String>), CommandOutput>,
        pub c_probes: BTreeMap<String, Vec<u8>>,
    }

    impl MockProbe {
        pub fn new(host_os: HostOs, host_arch: HostArch) -> Self {
            Self {
                host_os,
                host_arch,
                env: BTreeMap::new(),
                path_dirs: Vec::new(),
                files: BTreeMap::new(),
                dirs: BTreeSet::new(),
                dir_entries: BTreeMap::new(),
                commands: BTreeMap::new(),
                c_probes: BTreeMap::new(),
            }
        }

        fn norm(&self, path: &Path) -> String {
            let mut s = path.to_string_lossy().replace('\\', "/");
            while s.len() > 1 && s.ends_with('/') {
                s.pop();
            }
            if self.host_os == HostOs::Windows {
                s.make_ascii_lowercase();
            }
            s
        }

        pub fn with_env(mut self, key: &str, value: &str) -> Self {
            self.env.insert(key.to_owned(), value.to_owned());
            self
        }

        pub fn with_path_dir(mut self, dir: &str) -> Self {
            self.path_dirs.push(PathBuf::from(dir));
            self
        }

        pub fn with_file(mut self, path: &str, contents: &str) -> Self {
            let key = self.norm(Path::new(path));
            self.files.insert(key.clone(), contents.to_owned());
            // Register parent directories as existing dirs automatically.
            let mut cur = key.as_str();
            while let Some(idx) = cur.rfind('/') {
                if idx == 0 {
                    self.dirs.insert("/".to_owned());
                    break;
                }
                let parent = &cur[..idx];
                let child = &cur[idx + 1..];
                self.dirs.insert(parent.to_owned());
                let entry = self.dir_entries.entry(parent.to_owned()).or_default();
                if !entry.iter().any(|e| e == child) {
                    entry.push(child.to_owned());
                }
                cur = parent;
            }
            self
        }

        pub fn with_dir(mut self, path: &str) -> Self {
            let key = self.norm(Path::new(path));
            self.dirs.insert(key.clone());
            let mut cur = key.as_str();
            while let Some(idx) = cur.rfind('/') {
                if idx == 0 {
                    break;
                }
                let parent = &cur[..idx];
                let child = &cur[idx + 1..];
                self.dirs.insert(parent.to_owned());
                let entry = self.dir_entries.entry(parent.to_owned()).or_default();
                if !entry.iter().any(|e| e == child) {
                    entry.push(child.to_owned());
                }
                cur = parent;
            }
            self
        }

        pub fn with_cmd(
            mut self,
            program: &str,
            args: &[&str],
            success: bool,
            stdout: &str,
            stderr: &str,
        ) -> Self {
            let key = (
                self.norm(Path::new(program)),
                args.iter().map(|s| (*s).to_owned()).collect(),
            );
            self.commands.insert(
                key,
                CommandOutput {
                    success,
                    stdout: stdout.to_owned(),
                    stderr: stderr.to_owned(),
                },
            );
            self
        }

        pub fn with_c_probe(mut self, compiler: &str, object_bytes: &[u8]) -> Self {
            let key = self.norm(Path::new(compiler));
            self.c_probes.insert(key, object_bytes.to_vec());
            self
        }

        pub fn with_v2_engine(self, data_dir: &str, rev: &str) -> Self {
            let sep = if self.host_os == HostOs::Windows { "\\" } else { "/" };
            let discover = if self.host_os == HostOs::Windows {
                "fn64-discover.exe"
            } else {
                "fn64-discover"
            };
            let engine_dir = format!("{data_dir}{sep}aot-engine{sep}{rev}");
            let manifest = serde_json::json!({
                "schema": ENGINE_MANIFEST_SCHEMA_V2,
                "revision": rev,
                "discover_bin": discover,
                "shell_jsonl": "shell.jsonl",
                "rlib_dir": "target/release/deps",
            })
            .to_string();
            self.with_file(&format!("{engine_dir}{sep}engine.json"), &manifest)
                .with_file(&format!("{engine_dir}{sep}{discover}"), "stub")
                .with_file(&format!("{engine_dir}{sep}shell.jsonl"), "{}\n")
                .with_dir(&format!("{engine_dir}{sep}target{sep}release{sep}deps"))
        }
    }

    impl EnvProbe for MockProbe {
        fn host_os(&self) -> HostOs {
            self.host_os
        }

        fn host_arch(&self) -> HostArch {
            self.host_arch
        }

        fn env_var(&self, key: &str) -> Option<String> {
            self.env.get(key).cloned()
        }

        fn path_dirs(&self) -> Vec<PathBuf> {
            self.path_dirs.clone()
        }

        fn is_file(&self, path: &Path) -> bool {
            self.files.contains_key(&self.norm(path))
        }

        fn is_dir(&self, path: &Path) -> bool {
            self.dirs.contains(&self.norm(path))
        }

        fn read_to_string(&self, path: &Path) -> Option<String> {
            self.files.get(&self.norm(path)).cloned()
        }

        fn read_dir_names(&self, dir: &Path) -> Vec<String> {
            self.dir_entries
                .get(&self.norm(dir))
                .cloned()
                .unwrap_or_default()
        }

        fn run_command(&self, program: &Path, args: &[&str]) -> Option<CommandOutput> {
            let key = (
                self.norm(program),
                args.iter().map(|s| (*s).to_owned()).collect(),
            );
            self.commands.get(&key).cloned()
        }

        fn compile_c_probe(
            &self,
            compiler: &Path,
            _flags: &[String],
            _clang_cl_style: bool,
            _source: &str,
        ) -> Option<Vec<u8>> {
            self.c_probes.get(&self.norm(compiler)).cloned()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::MockProbe;
    use super::*;

    const REV: &str = "2a1b16d0b62a0000000000000000000000000000";

    #[test]
    fn parse_rustc_version_is_strict_and_rejects_wrong_versions() {
        assert_eq!(
            parse_rustc_version("rustc 1.100.0 (abc123456 2026-06-01)\n").as_deref(),
            Some("1.100.0")
        );
        assert!(is_exact_pinned_rustc_version("1.100.0"));

        for wrong in [
            "rustc 1.98.0 (111111111 2026-02-01)",
            "rustc 1.99.0 (222222222 2026-04-01)",
            "rustc 1.101.0 (333333333 2026-08-01)",
            "rustc 1.100.0-nightly (444444444 2026-05-01)",
            "rustc 1.100.0-beta.1 (555555555 2026-05-15)",
        ] {
            let parsed = parse_rustc_version(wrong).expect("version token parses");
            assert!(!is_exact_pinned_rustc_version(&parsed), "must reject {wrong}");
        }
        assert_eq!(parse_rustc_version(""), None);
        assert_eq!(parse_rustc_version("not rustc at all"), None);
    }

    #[test]
    fn setup_plan_windows_dev_with_rustc_1_100_and_msvc_is_ready_zero_download() {
        let data = r"C:\Users\dev\AppData\Roaming\fn64";
        let vswhere = r"C:\Program Files (x86)\Microsoft Visual Studio\Installer\vswhere.exe";
        let vs_root = r"C:\Program Files\Microsoft Visual Studio\2022\BuildTools";
        let link_exe = r"C:\Program Files\Microsoft Visual Studio\2022\BuildTools\VC\Tools\MSVC\14.42.34433\bin\Hostx64\x64\link.exe";
        let ucrt = r"C:\Program Files (x86)\Windows Kits\10\Lib\10.0.22621.0\ucrt\x64\ucrt.lib";
        let rustup = r"C:\Users\dev\.cargo\bin\rustup.exe";
        let rustc = r"C:\Users\dev\.rustup\toolchains\1.100.0-x86_64-pc-windows-msvc\bin\rustc.exe";

        let probe = MockProbe::new(HostOs::Windows, HostArch::X86_64)
            .with_env("ProgramFiles(x86)", r"C:\Program Files (x86)")
            .with_env("USERPROFILE", r"C:\Users\dev")
            .with_path_dir(r"C:\Users\dev\.cargo\bin")
            .with_file(vswhere, "stub")
            .with_cmd(
                vswhere,
                &[
                    "-latest",
                    "-products",
                    "*",
                    "-requires",
                    "Microsoft.VisualStudio.Component.VC.Tools.x86.x64",
                    "-property",
                    "installationPath",
                ],
                true,
                &format!("{vs_root}\r\n"),
                "",
            )
            .with_file(link_exe, "stub")
            .with_file(ucrt, "stub")
            .with_file(rustup, "stub")
            .with_cmd(rustup, &["--version"], true, "rustup 1.28.1\n", "")
            .with_cmd(
                rustup,
                &["toolchain", "list"],
                true,
                "1.100.0-x86_64-pc-windows-msvc (default)\n",
                "",
            )
            .with_cmd(
                rustup,
                &["which", "--toolchain", "1.100.0-x86_64-pc-windows-msvc", "rustc"],
                true,
                &format!("{rustc}\r\n"),
                "",
            )
            .with_file(rustc, "stub")
            .with_cmd(rustc, &["--version"], true, "rustc 1.100.0 (abc 2026-06-01)\n", "")
            .with_v2_engine(data, REV);

        let plan = probe_native_setup_with(&probe, Path::new(data), None, Some(REV));
        assert_eq!(plan.status, SetupStatus::Ready);
        assert_eq!(plan.target_triple, "x86_64-pc-windows-msvc");
        assert_eq!(plan.abi_lane, AbiLane::WindowsMsvc);
        assert_eq!(plan.total_download_bytes, 0);
        assert!(plan.missing_layers.is_empty());
        assert!(plan.remediation_steps.is_empty());
        assert_eq!(
            plan.detected_tools.rustc.as_ref().unwrap().source,
            ToolchainSource::RustupPinned
        );
        assert_eq!(
            plan.detected_tools.linker.as_ref().unwrap().kind,
            LinkerKind::WindowsMsvc
        );
        assert!(plan.detected_tools.layer1_engine.is_some());
    }

    #[test]
    fn setup_plan_macos_dev_with_rustc_1_100_and_clt_needs_layer1_only_zero_compiler_download() {
        let data = "/Users/dev/Library/Application Support/fn64";
        let rustc = "/opt/homebrew/bin/rustc";

        let probe = MockProbe::new(HostOs::MacOs, HostArch::Aarch64)
            .with_env("HOME", "/Users/dev")
            .with_path_dir("/opt/homebrew/bin")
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
            .with_file("/Library/Developer/CommandLineTools/usr/bin/ld", "stub")
            .with_file(rustc, "stub")
            .with_cmd(rustc, &["--version"], true, "rustc 1.100.0 (abc 2026-06-01)\n", "");

        let plan = probe_native_setup_with(&probe, Path::new(data), None, Some(REV));
        assert_eq!(plan.status, SetupStatus::NeedsLayer1);
        assert_eq!(plan.target_triple, "aarch64-apple-darwin");
        assert_eq!(plan.abi_lane, AbiLane::Aarch64AppleDarwin);
        assert_eq!(plan.missing_layers.len(), 1);
        assert_eq!(plan.missing_layers[0].id, LayerId::Layer1Engine);
        assert_eq!(plan.total_download_bytes, ESTIMATED_LAYER1_ENGINE_BYTES);
        assert_eq!(
            plan.detected_tools.rustc.as_ref().unwrap().source,
            ToolchainSource::PathPinned
        );
        assert_eq!(
            plan.detected_tools.linker.as_ref().unwrap().kind,
            LinkerKind::MacosAppleClt
        );
    }

    #[test]
    fn setup_plan_dev_with_rustup_and_wrong_rustc_1_98_recommends_minimal_install() {
        let data = "/Users/dev/Library/Application Support/fn64";
        let rustup = "/Users/dev/.cargo/bin/rustup";
        let rustc = "/Users/dev/.cargo/bin/rustc";

        let probe = MockProbe::new(HostOs::MacOs, HostArch::Aarch64)
            .with_env("HOME", "/Users/dev")
            .with_path_dir("/Users/dev/.cargo/bin")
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
            .with_file("/Library/Developer/CommandLineTools/usr/bin/ld", "stub")
            .with_file(rustup, "stub")
            .with_cmd(rustup, &["--version"], true, "rustup 1.28.1\n", "")
            .with_cmd(
                rustup,
                &["toolchain", "list"],
                true,
                "1.98.0-aarch64-apple-darwin (default)\n",
                "",
            )
            .with_file(rustc, "stub")
            .with_cmd(rustc, &["--version"], true, "rustc 1.98.0 (old 2026-02-01)\n", "")
            .with_v2_engine(data, REV);

        let plan = probe_native_setup_with(&probe, Path::new(data), None, Some(REV));
        assert_eq!(plan.status, SetupStatus::NeedsToolchain);
        assert!(plan.detected_tools.rustc.is_none());
        assert_eq!(plan.detected_tools.mismatched_rustc.len(), 1);
        assert_eq!(plan.detected_tools.mismatched_rustc[0].detected_version, "1.98.0");
        assert_eq!(plan.detected_tools.mismatched_rustc[0].required_version, "1.100.0");
        assert_eq!(plan.missing_layers.len(), 1);
        assert_eq!(plan.missing_layers[0].id, LayerId::Layer2Toolchain);
        assert_eq!(plan.total_download_bytes, ESTIMATED_LAYER2_TOOLCHAIN_BYTES);
        assert!(plan.remediation_steps.iter().any(|step| {
            step.command.as_deref() == Some("rustup toolchain install 1.100.0 --profile minimal")
        }));
    }

    #[test]
    fn setup_plan_zero_dev_tools_windows_gamer_selects_gnullvm_without_vs() {
        let data = r"C:\Users\gamer\AppData\Roaming\fn64";
        let probe = MockProbe::new(HostOs::Windows, HostArch::X86_64)
            .with_env("USERPROFILE", r"C:\Users\gamer")
            .with_env("ProgramFiles(x86)", r"C:\Program Files (x86)");

        let plan = probe_native_setup_with(&probe, Path::new(data), None, Some(REV));
        assert_eq!(plan.status, SetupStatus::NeedsSetup);
        assert_eq!(plan.target_triple, "x86_64-pc-windows-gnullvm");
        assert_eq!(plan.abi_lane, AbiLane::WindowsGnullvm);
        assert!(plan.detected_tools.rustc.is_none());
        assert!(plan.detected_tools.rustup.is_none());
        assert!(plan.detected_tools.linker.is_none());

        let ids: Vec<LayerId> = plan.missing_layers.iter().map(|l| l.id).collect();
        assert_eq!(
            ids,
            vec![
                LayerId::WindowsGnullvmStubs,
                LayerId::Layer2Toolchain,
                LayerId::Layer1Engine,
            ]
        );
        assert_eq!(
            plan.total_download_bytes,
            ESTIMATED_WINDOWS_GNULLVM_STUBS_BYTES
                + ESTIMATED_LAYER2_TOOLCHAIN_BYTES
                + ESTIMATED_LAYER1_ENGINE_BYTES
        );
        // Remediation must not require Visual Studio and must name gnullvm stubs.
        assert!(plan.remediation_steps.iter().any(|s| {
            s.title.contains("gnullvm") && s.title.contains("no Visual Studio")
        }));
    }

    #[test]
    fn setup_plan_cached_layer2_reports_zero_compiler_download_bytes() {
        let data = r"C:\Users\gamer\AppData\Roaming\fn64";
        let cached_root = r"C:\Users\gamer\AppData\Roaming\fn64\toolchains\rustc-1.100.0-x86_64-pc-windows-gnullvm";
        let cached_rustc = format!(r"{cached_root}\bin\rustc.exe");
        let cached_lld = format!(r"{cached_root}\bin\rust-lld.exe");
        let cached_crt = format!(
            r"{cached_root}\lib\rustlib\x86_64-pc-windows-gnullvm\lib\self-contained\crt2.o"
        );

        let self_contained = format!(
            r"{cached_root}\lib\rustlib\x86_64-pc-windows-gnullvm\lib\self-contained"
        );
        let mut probe = MockProbe::new(HostOs::Windows, HostArch::X86_64)
            .with_env("USERPROFILE", r"C:\Users\gamer")
            .with_file(&cached_rustc, "stub")
            .with_cmd(
                &cached_rustc,
                &["--version"],
                true,
                "rustc 1.100.0 (cached 2026-06-01)\n",
                "",
            )
            .with_file(&cached_lld, "stub")
            .with_file(&cached_crt, "stub");

        // Bare rust-mingw (only crt2.o without the Win32 import stubs like libadvapi32.a/libole32.a)
        // must NOT report WindowsGnullvmBundled ready.
        let bare_plan = probe_native_setup_with(&probe, Path::new(data), None, Some(REV));
        assert_eq!(bare_plan.status, SetupStatus::NeedsSetup);
        assert!(bare_plan.detected_tools.linker.is_none());
        assert!(bare_plan
            .missing_layers
            .iter()
            .any(|layer| layer.id == LayerId::WindowsGnullvmStubs));

        for stub_name in WINDOWS_GNULLVM_REQUIRED_WIN32_STUBS {
            probe = probe.with_file(&format!(r"{self_contained}\{stub_name}"), "stub");
        }

        let plan = probe_native_setup_with(&probe, Path::new(data), None, Some(REV));
        assert_eq!(plan.status, SetupStatus::NeedsLayer1);
        assert_eq!(plan.abi_lane, AbiLane::WindowsGnullvm);
        assert_eq!(
            plan.detected_tools.rustc.as_ref().unwrap().source,
            ToolchainSource::Fn64CachedLayer2
        );
        assert_eq!(
            plan.detected_tools.linker.as_ref().unwrap().kind,
            LinkerKind::WindowsGnullvmBundled
        );
        assert_eq!(plan.missing_layers.len(), 1);
        assert_eq!(plan.missing_layers[0].id, LayerId::Layer1Engine);
        assert_eq!(plan.total_download_bytes, ESTIMATED_LAYER1_ENGINE_BYTES);

        // Also verify official Rust 1.100.0 rustlib `<target>/bin/rust-lld.exe` path.
        let rustlib_lld = format!(
            r"{data}\toolchains\rustc-1.100.0-x86_64-pc-windows-gnullvm\lib\rustlib\x86_64-pc-windows-gnullvm\bin\rust-lld.exe"
        );
        let mut probe_rustlib_lld = MockProbe::new(HostOs::Windows, HostArch::X86_64)
            .with_file(&cached_rustc, "stub")
            .with_cmd(
                &cached_rustc,
                &["--version"],
                true,
                "rustc 1.100.0 (cached 2026-06-01)\n",
                "",
            )
            .with_file(&rustlib_lld, "stub")
            .with_file(&cached_crt, "stub");
        for stub_name in WINDOWS_GNULLVM_REQUIRED_WIN32_STUBS {
            probe_rustlib_lld =
                probe_rustlib_lld.with_file(&format!(r"{self_contained}\{stub_name}"), "stub");
        }
        let plan2 = probe_native_setup_with(&probe_rustlib_lld, Path::new(data), None, Some(REV));
        assert_eq!(plan2.status, SetupStatus::NeedsLayer1);
        assert_eq!(
            plan2.detected_tools.linker.as_ref().unwrap().kind,
            LinkerKind::WindowsGnullvmBundled
        );
        assert_eq!(
            plan2.detected_tools.linker.as_ref().unwrap().path.as_deref(),
            Some(Path::new(&rustlib_lld))
        );

        // Stubs placed only under unreachable `<sysroot>\mingw-w64\lib\` (not `self-contained\`)
        // must be rejected because `rustc -C link-self-contained=yes` does not search `mingw-w64\lib`.
        let unreachable_dir = format!(r"{cached_root}\mingw-w64\lib");
        let mut probe_unreachable = MockProbe::new(HostOs::Windows, HostArch::X86_64)
            .with_file(&cached_rustc, "stub")
            .with_cmd(
                &cached_rustc,
                &["--version"],
                true,
                "rustc 1.100.0 (cached 2026-06-01)\n",
                "",
            )
            .with_file(&rustlib_lld, "stub")
            .with_file(&cached_crt, "stub")
            .with_file(&format!(r"{unreachable_dir}\crt2.o"), "stub")
            .with_file(&format!(r"{unreachable_dir}\libkernel32.a"), "stub");
        for stub_name in WINDOWS_GNULLVM_REQUIRED_WIN32_STUBS {
            probe_unreachable =
                probe_unreachable.with_file(&format!(r"{unreachable_dir}\{stub_name}"), "stub");
        }
        let unreachable_plan =
            probe_native_setup_with(&probe_unreachable, Path::new(data), None, Some(REV));
        assert_eq!(unreachable_plan.status, SetupStatus::NeedsSetup);
        assert!(unreachable_plan.detected_tools.linker.is_none());
        assert!(unreachable_plan
            .missing_layers
            .iter()
            .any(|layer| layer.id == LayerId::WindowsGnullvmStubs));
    }

    #[test]
    fn setup_plan_linux_checks_cc_linker_and_audio_display_vulkan_hints() {
        let data = "/home/dev/.local/share/fn64";
        let rustc = "/home/dev/.local/share/fn64/toolchains/rustc-1.100.0-x86_64-unknown-linux-gnu/bin/rustc";

        // Missing dev libs but cc + ld + rustc + engine present -> NeedsLinker with hints.
        let probe_missing_libs = MockProbe::new(HostOs::Linux, HostArch::X86_64)
            .with_env("HOME", "/home/dev")
            .with_path_dir("/usr/bin")
            .with_file("/usr/bin/cc", "stub")
            .with_file("/usr/bin/ld", "stub")
            .with_file(rustc, "stub")
            .with_cmd(rustc, &["--version"], true, "rustc 1.100.0 (linux 2026-06-01)\n", "")
            .with_v2_engine(data, REV);

        let plan = probe_native_setup_with(&probe_missing_libs, Path::new(data), None, Some(REV));
        assert_eq!(plan.status, SetupStatus::NeedsLinker);
        assert_eq!(plan.target_triple, "x86_64-unknown-linux-gnu");
        assert_eq!(plan.abi_lane, AbiLane::X86_64UnknownLinuxGnu);
        let libs = plan.detected_tools.linux_dev_libs.as_ref().unwrap();
        assert!(!libs.libasound_present);
        assert!(!libs.wayland_or_x11_present);
        assert!(!libs.vulkan_loader_present);
        assert_eq!(libs.missing_hints.len(), 3);
        assert_eq!(plan.total_download_bytes, 0);

        // With all three Linux libraries present -> Ready!
        let probe_ready = probe_missing_libs
            .with_file("/usr/lib/x86_64-linux-gnu/libasound.so.2", "stub")
            .with_file("/usr/lib/x86_64-linux-gnu/libwayland-client.so.0", "stub")
            .with_file("/usr/lib/x86_64-linux-gnu/libvulkan.so.1", "stub");
        let ready_plan = probe_native_setup_with(&probe_ready, Path::new(data), None, Some(REV));
        assert_eq!(ready_plan.status, SetupStatus::Ready);
        assert!(ready_plan.missing_layers.is_empty());
        assert_eq!(ready_plan.total_download_bytes, 0);
        assert!(ready_plan
            .detected_tools
            .linux_dev_libs
            .as_ref()
            .unwrap()
            .missing_hints
            .is_empty());
    }

    #[test]
    fn setup_plan_macos_missing_clt_reports_xcode_select_remediation() {
        let data = "/Users/dev/Library/Application Support/fn64";
        let rustc = "/Users/dev/Library/Application Support/fn64/toolchains/rustc-1.100.0-aarch64-apple-darwin/bin/rustc";

        let probe = MockProbe::new(HostOs::MacOs, HostArch::Aarch64)
            .with_file("/usr/bin/xcode-select", "stub")
            .with_cmd(
                "/usr/bin/xcode-select",
                &["-p"],
                false,
                "",
                "xcode-select: error: unable to get active developer directory\n",
            )
            .with_file(rustc, "stub")
            .with_cmd(rustc, &["--version"], true, "rustc 1.100.0 (mac 2026-06-01)\n", "")
            .with_v2_engine(data, REV);

        let plan = probe_native_setup_with(&probe, Path::new(data), None, Some(REV));
        assert_eq!(plan.status, SetupStatus::NeedsLinker);
        assert!(plan.detected_tools.linker.is_none());
        assert_eq!(plan.missing_layers.len(), 1);
        assert_eq!(plan.missing_layers[0].id, LayerId::MacosAppleClt);
        assert_eq!(plan.total_download_bytes, 0);
        assert!(plan
            .remediation_steps
            .iter()
            .any(|s| s.command.as_deref() == Some("xcode-select --install")));
    }

    #[test]
    fn setup_plan_serializes_cleanly_to_json_with_expected_schema() {
        let data = "/Users/dev/Library/Application Support/fn64";
        let probe = MockProbe::new(HostOs::MacOs, HostArch::Aarch64);
        let plan = probe_native_setup_with(&probe, Path::new(data), None, Some(REV));
        let val = serde_json::to_value(&plan).unwrap();
        assert_eq!(val["schema"], SETUP_PLAN_SCHEMA);
        assert_eq!(val["status"], "needs_setup");
        assert_eq!(val["pinned_rustc_version"], "1.100.0");
        assert_eq!(val["target_triple"], "aarch64-apple-darwin");
        assert_eq!(val["abi_lane"], "aarch64-apple-darwin");
        assert!(val["detected_tools"].is_object());
        assert!(val["missing_layers"].is_array());
        assert!(val["total_download_bytes"].is_u64());
        assert!(val["remediation_steps"].is_array());
        let sum: u64 = val["missing_layers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["estimated_download_bytes"].as_u64().unwrap())
            .sum();
        assert_eq!(val["total_download_bytes"].as_u64().unwrap(), sum);
    }

    #[test]
    fn setup_plan_pinned_rustc_version_matches_rust_toolchain_toml() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let toolchain_toml_path = manifest_dir.join("../../rust-toolchain.toml");
        let text = std::fs::read_to_string(&toolchain_toml_path).unwrap_or_else(|err| {
            panic!("failed to read {}: {err}", toolchain_toml_path.display())
        });
        let doc: toml::Value = toml::from_str(&text).expect("valid rust-toolchain.toml");
        let channel = doc
            .get("toolchain")
            .and_then(|t| t.get("channel"))
            .and_then(toml::Value::as_str)
            .expect("rust-toolchain.toml must define [toolchain].channel");
        assert_eq!(
            PINNED_RUSTC_VERSION, channel,
            "PINNED_RUSTC_VERSION drifted from rust-toolchain.toml"
        );
    }

    #[test]
    fn setup_plan_probe_command_disables_rustup_auto_install_and_skips_path_after_match() {
        let cmd = build_probe_command(Path::new("rustc"), &["--version"]);
        let has_auto_install_zero = cmd.get_envs().any(|(k, v)| {
            k == std::ffi::OsStr::new("RUSTUP_AUTO_INSTALL")
                && v == Some(std::ffi::OsStr::new("0"))
        });
        assert!(
            has_auto_install_zero,
            "SystemProbe commands must set RUSTUP_AUTO_INSTALL=0"
        );

        // When cached Layer 2 already satisfies pinned 1.100.0, a wrong-version
        // rustc on PATH must not be probed or recorded as a mismatch.
        let data = "/Users/dev/Library/Application Support/fn64";
        let cached_rustc = "/Users/dev/Library/Application Support/fn64/toolchains/rustc-1.100.0-aarch64-apple-darwin/bin/rustc";
        let path_rustc = "/Users/dev/.cargo/bin/rustc";

        let probe = MockProbe::new(HostOs::MacOs, HostArch::Aarch64)
            .with_env("HOME", "/Users/dev")
            .with_path_dir("/Users/dev/.cargo/bin")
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
            .with_file("/Library/Developer/CommandLineTools/usr/bin/ld", "stub")
            .with_file(cached_rustc, "stub")
            .with_cmd(cached_rustc, &["--version"], true, "rustc 1.100.0 (cached)\n", "")
            .with_file(path_rustc, "stub")
            .with_cmd(path_rustc, &["--version"], true, "rustc 1.98.0 (wrong-shim)\n", "")
            .with_v2_engine(data, REV);

        let plan = probe_native_setup_with(&probe, Path::new(data), None, Some(REV));
        assert_eq!(plan.status, SetupStatus::Ready);
        assert_eq!(
            plan.detected_tools.rustc.as_ref().unwrap().source,
            ToolchainSource::Fn64CachedLayer2
        );
        assert!(
            plan.detected_tools.mismatched_rustc.is_empty(),
            "PATH rustc should not be probed once an exact pinned match is found"
        );
    }

    #[test]
    fn setup_plan_c_shard_backend_selection_matches_cross_platform_matrix() {
        let macho = |cputype: u32| -> Vec<u8> {
            let mut b = vec![0u8; 8];
            b[..4].copy_from_slice(&0xfeed_facfu32.to_le_bytes());
            b[4..8].copy_from_slice(&cputype.to_le_bytes());
            b
        };
        let elf = |machine: u16| -> Vec<u8> {
            let mut b = vec![0u8; 20];
            b[..4].copy_from_slice(b"\x7fELF");
            b[4] = 2;
            b[5] = 1;
            b[18..20].copy_from_slice(&machine.to_le_bytes());
            b
        };
        let coff = |machine: u16| -> Vec<u8> {
            let mut b = vec![0u8; 4];
            b[..2].copy_from_slice(&machine.to_le_bytes());
            b
        };

        let mac_data = "/Users/dev/Library/Application Support/fn64";
        let mac_clang = "/Library/Developer/CommandLineTools/usr/bin/clang";
        let mac_probe = MockProbe::new(HostOs::MacOs, HostArch::Aarch64)
            .with_file("/usr/bin/xcode-select", "stub")
            .with_cmd(
                "/usr/bin/xcode-select",
                &["-p"],
                true,
                "/Library/Developer/CommandLineTools\n",
                "",
            )
            .with_dir("/Library/Developer/CommandLineTools")
            .with_file(mac_clang, "stub")
            .with_cmd(mac_clang, &["--version"], true, "Apple clang version 21.0.0\n", "")
            .with_c_probe(mac_clang, &macho(0x0100_000c))
            .with_file("/Library/Developer/CommandLineTools/usr/bin/ld", "stub");
        let mac_plan = probe_native_setup_with(&mac_probe, Path::new(mac_data), None, Some(REV));
        assert_eq!(mac_plan.default_shard_backend, ShardBackendSelection::C);
        assert_eq!(
            mac_plan.detected_tools.c_shard_compiler.as_ref().unwrap().flavor,
            CShardCompilerFlavor::Clang
        );

        // macOS without Apple CLT still has /usr/bin/clang shim -> must NOT advertise C shards.
        let mac_no_clt = MockProbe::new(HostOs::MacOs, HostArch::Aarch64)
            .with_path_dir("/usr/bin")
            .with_file("/usr/bin/xcode-select", "stub")
            .with_cmd("/usr/bin/xcode-select", &["-p"], false, "", "no developer tools")
            .with_file("/usr/bin/clang", "shim");
        let mac_no_clt_plan =
            probe_native_setup_with(&mac_no_clt, Path::new(mac_data), None, Some(REV));
        assert_eq!(mac_no_clt_plan.default_shard_backend, ShardBackendSelection::Rust);
        assert!(mac_no_clt_plan.detected_tools.c_shard_compiler.is_none());

        // macOS ARM64 compiler emitting x86_64 Mach-O must be rejected.
        let mac_wrong_arch = MockProbe::new(HostOs::MacOs, HostArch::Aarch64)
            .with_file("/usr/bin/xcode-select", "stub")
            .with_cmd(
                "/usr/bin/xcode-select",
                &["-p"],
                true,
                "/Library/Developer/CommandLineTools\n",
                "",
            )
            .with_dir("/Library/Developer/CommandLineTools")
            .with_file(mac_clang, "stub")
            .with_cmd(mac_clang, &["--version"], true, "Apple clang version 21.0.0\n", "")
            .with_c_probe(mac_clang, &macho(0x0100_0007))
            .with_file("/Library/Developer/CommandLineTools/usr/bin/ld", "stub");
        let mac_wrong_arch_plan =
            probe_native_setup_with(&mac_wrong_arch, Path::new(mac_data), None, Some(REV));
        assert_eq!(mac_wrong_arch_plan.default_shard_backend, ShardBackendSelection::Rust);
        assert!(mac_wrong_arch_plan.detected_tools.c_shard_compiler.is_none());

        let linux_data = "/home/dev/.local/share/fn64";
        let linux_gcc_probe = MockProbe::new(HostOs::Linux, HostArch::X86_64)
            .with_path_dir("/usr/bin")
            .with_file("/usr/bin/gcc", "stub")
            .with_cmd(
                "/usr/bin/gcc",
                &["--version"],
                true,
                "gcc (Ubuntu 13.2.0) 13.2.0\nCopyright (C) Free Software Foundation, Inc.\n",
                "",
            )
            .with_c_probe("/usr/bin/gcc", &elf(0x003e))
            .with_file("/usr/bin/ld", "stub");
        let linux_plan =
            probe_native_setup_with(&linux_gcc_probe, Path::new(linux_data), None, Some(REV));
        assert_eq!(linux_plan.default_shard_backend, ShardBackendSelection::C);
        assert_eq!(
            linux_plan.detected_tools.c_shard_compiler.as_ref().unwrap().flavor,
            CShardCompilerFlavor::Gcc
        );

        // Linux compiler with failing --version or wrong-arch ELF must NOT be accepted.
        let linux_broken_gcc = MockProbe::new(HostOs::Linux, HostArch::X86_64)
            .with_path_dir("/usr/bin")
            .with_file("/usr/bin/gcc", "stub")
            .with_cmd("/usr/bin/gcc", &["--version"], false, "", "exec error")
            .with_file("/usr/bin/ld", "stub");
        let linux_broken_plan =
            probe_native_setup_with(&linux_broken_gcc, Path::new(linux_data), None, Some(REV));
        assert_eq!(linux_broken_plan.default_shard_backend, ShardBackendSelection::Rust);
        assert!(linux_broken_plan.detected_tools.c_shard_compiler.is_none());

        let linux_wrong_arch = MockProbe::new(HostOs::Linux, HostArch::X86_64)
            .with_path_dir("/usr/bin")
            .with_file("/usr/bin/gcc", "stub")
            .with_cmd(
                "/usr/bin/gcc",
                &["--version"],
                true,
                "gcc (Ubuntu 13.2.0) 13.2.0\nCopyright (C) Free Software Foundation, Inc.\n",
                "",
            )
            .with_c_probe("/usr/bin/gcc", &elf(0x00b7))
            .with_file("/usr/bin/ld", "stub");
        let linux_wrong_arch_plan =
            probe_native_setup_with(&linux_wrong_arch, Path::new(linux_data), None, Some(REV));
        assert_eq!(linux_wrong_arch_plan.default_shard_backend, ShardBackendSelection::Rust);
        assert!(linux_wrong_arch_plan.detected_tools.c_shard_compiler.is_none());

        // Windows MSVC with bare cl.exe/link.exe (no clang/clang-cl) must fall back to Rust shards.
        let win_data = r"C:\Users\dev\AppData\Roaming\fn64";
        let msvc_bin = r"C:\Program Files\Microsoft Visual Studio\2022\BuildTools\VC\Tools\MSVC\14.42.34433\bin\Hostx64\x64";
        let link_exe = format!(r"{msvc_bin}\link.exe");
        let cl_exe = format!(r"{msvc_bin}\cl.exe");
        let ucrt = r"C:\Program Files (x86)\Windows Kits\10\Lib\10.0.22621.0\ucrt\x64\ucrt.lib";
        let win_msvc_no_clang = MockProbe::new(HostOs::Windows, HostArch::X86_64)
            .with_path_dir(msvc_bin)
            .with_file(&link_exe, "stub")
            .with_file(&cl_exe, "stub")
            .with_file(ucrt, "stub")
            .with_env("ProgramFiles(x86)", r"C:\Program Files (x86)");
        let win_msvc_plan =
            probe_native_setup_with(&win_msvc_no_clang, Path::new(win_data), None, Some(REV));
        assert_eq!(win_msvc_plan.abi_lane, AbiLane::WindowsMsvc);
        assert_eq!(win_msvc_plan.default_shard_backend, ShardBackendSelection::Rust);
        assert!(win_msvc_plan.detected_tools.c_shard_compiler.is_none());

        // Windows MSVC with clang-cl.exe passing C99 smoke probe selects C shards with ClangCl flavor.
        let clang_cl = r"C:\Program Files\LLVM\bin\clang-cl.exe";
        let win_msvc_clang_cl = MockProbe::new(HostOs::Windows, HostArch::X86_64)
            .with_path_dir(msvc_bin)
            .with_path_dir(r"C:\Program Files\LLVM\bin")
            .with_file(&link_exe, "stub")
            .with_file(ucrt, "stub")
            .with_file(clang_cl, "stub")
            .with_cmd(clang_cl, &["--version"], true, "clang version 19.1.0\n", "")
            .with_c_probe(clang_cl, &coff(0x8664))
            .with_env("ProgramFiles(x86)", r"C:\Program Files (x86)");
        let win_clang_cl_plan =
            probe_native_setup_with(&win_msvc_clang_cl, Path::new(win_data), None, Some(REV));
        assert_eq!(win_clang_cl_plan.abi_lane, AbiLane::WindowsMsvc);
        assert_eq!(win_clang_cl_plan.default_shard_backend, ShardBackendSelection::C);
        assert_eq!(
            win_clang_cl_plan
                .detected_tools
                .c_shard_compiler
                .as_ref()
                .unwrap()
                .flavor,
            CShardCompilerFlavor::ClangCl
        );

        // Windows MSVC clang-cl whose C99 smoke probe fails must NOT be accepted.
        let win_broken_clang_cl = MockProbe::new(HostOs::Windows, HostArch::X86_64)
            .with_path_dir(msvc_bin)
            .with_path_dir(r"C:\Program Files\LLVM\bin")
            .with_file(&link_exe, "stub")
            .with_file(ucrt, "stub")
            .with_file(clang_cl, "stub")
            .with_cmd(clang_cl, &["--version"], true, "clang version 19.1.0\n", "")
            .with_env("ProgramFiles(x86)", r"C:\Program Files (x86)");
        let win_broken_plan =
            probe_native_setup_with(&win_broken_clang_cl, Path::new(win_data), None, Some(REV));
        assert_eq!(win_broken_plan.default_shard_backend, ShardBackendSelection::Rust);
        assert!(win_broken_plan.detected_tools.c_shard_compiler.is_none());

        // Windows gnullvm without clang.exe falls back to Rust shards; with verified clang.exe selects C.
        let win_gnullvm_no_clang = MockProbe::new(HostOs::Windows, HostArch::X86_64);
        let plan_gn_rust =
            probe_native_setup_with(&win_gnullvm_no_clang, Path::new(win_data), None, Some(REV));
        assert_eq!(plan_gn_rust.abi_lane, AbiLane::WindowsGnullvm);
        assert_eq!(plan_gn_rust.default_shard_backend, ShardBackendSelection::Rust);
        assert!(plan_gn_rust.detected_tools.c_shard_compiler.is_none());

        let clang_exe = r"C:\Program Files\LLVM\bin\clang.exe";
        let win_gnullvm_clang = MockProbe::new(HostOs::Windows, HostArch::X86_64)
            .with_path_dir(r"C:\Program Files\LLVM\bin")
            .with_file(clang_exe, "stub")
            .with_cmd(clang_exe, &["--version"], true, "clang version 19.1.0\n", "")
            .with_c_probe(clang_exe, &coff(0x8664));
        let plan_gn_c =
            probe_native_setup_with(&win_gnullvm_clang, Path::new(win_data), None, Some(REV));
        assert_eq!(plan_gn_c.abi_lane, AbiLane::WindowsGnullvm);
        assert_eq!(plan_gn_c.default_shard_backend, ShardBackendSelection::C);
        assert_eq!(
            plan_gn_c.detected_tools.c_shard_compiler.as_ref().unwrap().flavor,
            CShardCompilerFlavor::Clang
        );
    }

    #[test]
    fn setup_plan_c_probe_tempdir_is_exclusive_and_preserves_preexisting_dirs() {
        let parent = tempfile::tempdir().unwrap();
        let preexisting = parent.path().join("fn64-c-probe-preexisting");
        std::fs::create_dir_all(&preexisting).unwrap();
        let sentinel = preexisting.join("sentinel.txt");
        std::fs::write(&sentinel, "do-not-delete").unwrap();

        let dir_a = create_c_probe_tempdir_in(parent.path()).unwrap();
        let dir_b = create_c_probe_tempdir_in(parent.path()).unwrap();
        let path_a = dir_a.path().to_path_buf();
        let path_b = dir_b.path().to_path_buf();
        assert_ne!(path_a, path_b);
        assert_ne!(path_a, preexisting);
        assert_ne!(path_b, preexisting);
        assert!(path_a.is_dir() && path_b.is_dir());

        drop(dir_a);
        drop(dir_b);
        assert!(!path_a.exists() && !path_b.exists());
        assert!(preexisting.is_dir());
        assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "do-not-delete");
    }
}
