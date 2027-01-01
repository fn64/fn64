//! C objects contain no Rust metadata. Their inputs are the emitted C, the
//! target compiler and its flags, independent of the final driver's rlibs.
use super::{
    create_private_dir, refuse_killed_compiler, sha256_hex, update_len_prefixed,
    validate_cached_artifact, CacheDisposition, ShardOutcome, TempDirGuard, SHARD_KEY_PREFIX_LEN,
};
use fn64_cpu_runtime_codegen::turns::c::C_FLAGS;
use sha2::{Digest, Sha256};
use std::{
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const CACHE_KEY_DOMAIN: &[u8] = b"fn64-c-object-v3";
pub(super) const C_SHARD_STAGING_PREFIX: &str = ".cs";

/// Environment variables that silently inject compiler flags outside our
/// explicit flag list and cache key (`CL`/`_CL_` for MSVC/`clang-cl`,
/// `CCC_OVERRIDE_OPTIONS` for Apple/LLVM Clang).
const STRIPPED_COMPILER_ENV_VARS: &[&str] = &["CL", "_CL_", "CCC_OVERRIDE_OPTIONS"];

/// Freestanding C99 probe exercising every extension and idiom emitted by
/// `turns/c.rs` and `turns/hot.h`: `<stdint.h>`, compound literals,
/// `always_inline`, `noinline`, `__builtin_memcpy`, and `__builtin_trap`.
const COMPILER_SMOKE_SOURCE: &str = r#"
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::commands) enum CompilerFlavor {
    /// Clang GNU-style driver (`clang`, or Unix `cc` backed by Clang).
    Clang,
    /// Clang MSVC-style driver (`clang-cl.exe` on Windows MSVC).
    ClangCl,
    /// GCC GNU-style driver (`gcc`, or Unix `cc` backed by GCC).
    Gcc,
}

impl CompilerFlavor {
    pub(in crate::commands) fn name(self) -> &'static str {
        match self {
            Self::Clang => "clang",
            Self::ClangCl => "clang-cl",
            Self::Gcc => "gcc",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::commands) struct DetectedCompiler {
    pub(in crate::commands) path: PathBuf,
    pub(in crate::commands) flavor: CompilerFlavor,
    pub(in crate::commands) target_triple: String,
    pub(in crate::commands) version_output: String,
    pub(in crate::commands) flags: Vec<String>,
}

impl DetectedCompiler {
    pub(in crate::commands) fn flags(&self) -> &[String] {
        &self.flags
    }

    fn object_extension(&self) -> &'static str {
        if cfg!(windows) {
            "obj"
        } else {
            "o"
        }
    }

    fn compile_args(&self, input: &Path, output: &Path) -> Vec<OsString> {
        let mut args: Vec<OsString> = self.flags.iter().map(OsString::from).collect();
        args.push(input.as_os_str().to_os_string());
        match self.flavor {
            CompilerFlavor::Clang | CompilerFlavor::Gcc => {
                args.push(OsString::from("-o"));
                args.push(output.as_os_str().to_os_string());
            }
            CompilerFlavor::ClangCl => {
                let mut out_arg = OsString::from("/Fo");
                out_arg.push(output.as_os_str());
                args.push(out_arg);
            }
        }
        args
    }
}

/// Compact object filename using the same 24-hex prefix budget as Rust shard
/// `.rlib` files so Windows MSVC paths stay well under `MAX_PATH`. The full
/// 64-hex key is still stored and validated in the `.sha256` sidecar.
pub(super) fn shard_object_filename(key: &str, ext: &str) -> String {
    assert!(
        key.len() >= SHARD_KEY_PREFIX_LEN,
        "C shard cache key must be at least {SHARD_KEY_PREFIX_LEN} hex chars"
    );
    format!("fn64_c_{}.{ext}", &key[..SHARD_KEY_PREFIX_LEN])
}

fn compiler_command(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    for var in STRIPPED_COMPILER_ENV_VARS {
        cmd.env_remove(var);
    }
    cmd
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HostPlatform {
    MacOs,
    LinuxUnix,
    WindowsMsvc,
    WindowsGnu,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct HostTarget {
    platform: HostPlatform,
    arch: &'static str,
}

impl HostTarget {
    fn current() -> Self {
        let platform = if cfg!(target_os = "macos") {
            HostPlatform::MacOs
        } else if cfg!(all(windows, target_env = "msvc")) {
            HostPlatform::WindowsMsvc
        } else if cfg!(windows) {
            HostPlatform::WindowsGnu
        } else {
            HostPlatform::LinuxUnix
        };
        Self {
            platform,
            arch: env::consts::ARCH,
        }
    }

    fn triple(self) -> String {
        match self.platform {
            HostPlatform::MacOs => format!("{}-apple-darwin", self.arch),
            HostPlatform::LinuxUnix => format!("{}-unknown-linux-gnu", self.arch),
            HostPlatform::WindowsMsvc => format!("{}-pc-windows-msvc", self.arch),
            HostPlatform::WindowsGnu => format!("{}-pc-windows-gnu", self.arch),
        }
    }
}

fn candidate_names(platform: HostPlatform) -> &'static [&'static str] {
    match platform {
        HostPlatform::MacOs => &["clang", "cc"],
        HostPlatform::LinuxUnix => &["clang", "cc", "gcc"],
        // Never select MSVC `cl.exe`: `turns/c.rs` and `turns/hot.h` use
        // Clang/GCC freestanding builtins and attributes, and `cl.exe` does
        // not accept GNU/Clang flags.
        HostPlatform::WindowsMsvc => &["clang.exe", "clang-cl.exe"],
        HostPlatform::WindowsGnu => &["clang.exe"],
    }
}

/// Classify a candidate compiler binary from its executable stem and `--version`
/// text. Returns `None` for unsupported drivers (including MSVC `cl.exe`).
fn classify_compiler(
    platform: HostPlatform,
    program_name: &str,
    version_output: &str,
) -> Option<CompilerFlavor> {
    let lower_name = program_name.to_ascii_lowercase();
    let lower_ver = version_output.to_ascii_lowercase();
    if lower_name == "cl" || lower_name == "cl.exe" {
        return None;
    }
    if lower_name.starts_with("clang-cl") {
        return (platform == HostPlatform::WindowsMsvc && lower_ver.contains("clang"))
            .then_some(CompilerFlavor::ClangCl);
    }
    if lower_ver.contains("clang") {
        return Some(CompilerFlavor::Clang);
    }
    if matches!(platform, HostPlatform::LinuxUnix | HostPlatform::MacOs)
        && (lower_ver.contains("gcc") || lower_ver.contains("free software foundation"))
    {
        return Some(CompilerFlavor::Gcc);
    }
    None
}

/// Build ordered flag sets to try for `(target, flavor)`. For Clang drivers,
/// try `--no-default-config` first and fall back to omitting it if an older
/// Clang release rejects the flag.
fn flag_candidates(target: HostTarget, flavor: CompilerFlavor) -> Vec<Vec<String>> {
    match (target.platform, flavor) {
        (HostPlatform::MacOs | HostPlatform::LinuxUnix, CompilerFlavor::Clang) => {
            let primary: Vec<String> = C_FLAGS.iter().map(|&f| f.to_owned()).collect();
            let fallback: Vec<String> = C_FLAGS
                .iter()
                .copied()
                .filter(|&f| f != "--no-default-config")
                .map(str::to_owned)
                .collect();
            vec![primary, fallback]
        }
        (HostPlatform::MacOs | HostPlatform::LinuxUnix, CompilerFlavor::Gcc) => {
            // GCC does not accept Clang's `--no-default-config`.
            let flags: Vec<String> = C_FLAGS
                .iter()
                .copied()
                .filter(|&f| f != "--no-default-config")
                .map(str::to_owned)
                .collect();
            vec![flags]
        }
        (HostPlatform::WindowsMsvc, CompilerFlavor::Clang) => {
            let triple = format!("--target={}", target.triple());
            let mut primary = vec![triple.clone()];
            primary.extend(C_FLAGS.iter().map(|&f| f.to_owned()));
            let mut fallback = vec![triple];
            fallback.extend(
                C_FLAGS
                    .iter()
                    .copied()
                    .filter(|&f| f != "--no-default-config")
                    .map(str::to_owned),
            );
            vec![primary, fallback]
        }
        (HostPlatform::WindowsMsvc, CompilerFlavor::ClangCl) => {
            let triple = format!("--target={}", target.triple());
            let primary = vec![
                triple.clone(),
                "/clang:-std=c99".to_owned(),
                "/O2".to_owned(),
                "/clang:-ffreestanding".to_owned(),
                "/clang:-funwind-tables".to_owned(),
                "/clang:--no-default-config".to_owned(),
                "/c".to_owned(),
            ];
            let fallback = vec![
                triple,
                "/clang:-std=c99".to_owned(),
                "/O2".to_owned(),
                "/clang:-ffreestanding".to_owned(),
                "/clang:-funwind-tables".to_owned(),
                "/c".to_owned(),
            ];
            vec![primary, fallback]
        }
        (HostPlatform::WindowsGnu, CompilerFlavor::Clang) => {
            let triple = format!("--target={}", target.triple());
            let mut primary = vec![triple.clone()];
            primary.extend(C_FLAGS.iter().map(|&f| f.to_owned()));
            let mut fallback = vec![triple];
            fallback.extend(
                C_FLAGS
                    .iter()
                    .copied()
                    .filter(|&f| f != "--no-default-config")
                    .map(str::to_owned),
            );
            vec![primary, fallback]
        }
        _ => Vec::new(),
    }
}

/// Verify that a compiled probe object matches the host's native object format
/// AND CPU architecture so a cross-compiler or overridden target arch is never
/// accepted.
fn object_matches_host(target: HostTarget, bytes: &[u8]) -> bool {
    match target.platform {
        HostPlatform::MacOs => {
            if bytes.len() < 8 {
                return false;
            }
            // Little-endian 64-bit Mach-O: MH_MAGIC_64 (0xfeedfacf) followed
            // by 32-bit little-endian `cputype`.
            let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            if magic != 0xfeed_facf {
                return false;
            }
            let cputype = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
            match target.arch {
                "aarch64" => cputype == 0x0100_000c, // CPU_TYPE_ARM64
                "x86_64" => cputype == 0x0100_0007,  // CPU_TYPE_X86_64
                _ => false,
            }
        }
        HostPlatform::LinuxUnix => {
            if bytes.len() < 20 {
                return false;
            }
            // ELF64 little-endian header: magic + EI_CLASS=2 + EI_DATA=1 + e_machine at offset 18.
            if &bytes[..4] != b"\x7fELF" || bytes[4] != 2 || bytes[5] != 1 {
                return false;
            }
            let machine = u16::from_le_bytes([bytes[18], bytes[19]]);
            match target.arch {
                "x86_64" => machine == 0x003e,  // EM_X86_64
                "aarch64" => machine == 0x00b7, // EM_AARCH64
                _ => false,
            }
        }
        HostPlatform::WindowsMsvc | HostPlatform::WindowsGnu => {
            if bytes.len() < 2 {
                return false;
            }
            let machine = u16::from_le_bytes([bytes[0], bytes[1]]);
            match target.arch {
                "x86_64" => machine == 0x8664,
                "aarch64" => machine == 0xaa64,
                _ => false,
            }
        }
    }
}

fn find_candidate_paths(platform: HostPlatform) -> Vec<(String, PathBuf)> {
    let path_dirs: Vec<PathBuf> = env::split_paths(&env::var_os("PATH").unwrap_or_default()).collect();
    let mut found = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for &name in candidate_names(platform) {
        if let Some(candidate) = path_dirs
            .iter()
            .map(|dir| dir.join(name))
            .find(|p| p.is_file())
        {
            let resolved = resolve_macos_shim(name, candidate);
            if let Ok(path) = resolved {
                if seen.insert(path.clone()) {
                    found.push((name.to_owned(), path));
                }
            }
        }
    }
    found
}

fn resolve_macos_shim(name: &str, path: PathBuf) -> Result<PathBuf, String> {
    // /usr/bin/clang and /usr/bin/cc on macOS are shims shared by different
    // Xcode/CLT installations; resolve the real binary for accurate hashing.
    #[cfg(target_os = "macos")]
    if path == Path::new("/usr/bin/clang") || path == Path::new("/usr/bin/cc") {
        let out = Command::new("xcrun")
            .args(["--find", name])
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(format!("xcrun could not locate {name}"));
        }
        return Ok(String::from_utf8(out.stdout)
            .map_err(|e| e.to_string())?
            .trim()
            .into());
    }
    let _ = name;
    Ok(path)
}

fn strip_windows_verbatim(path: PathBuf) -> PathBuf {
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

fn smoke_verify_compiler(target: HostTarget, compiler: &DetectedCompiler) -> Result<(), String> {
    let stage = TempDirGuard::create(&env::temp_dir(), "fn64-c-probe")?;
    let stage_path = strip_windows_verbatim(stage.path().to_path_buf());
    let input = stage_path.join("probe.c");
    let output = stage_path.join(format!("probe.{}", compiler.object_extension()));
    fs::write(&input, COMPILER_SMOKE_SOURCE).map_err(|e| format!("writing C probe: {e}"))?;
    let result = compiler_command(&compiler.path)
        .args(compiler.compile_args(&input, &output))
        .output()
        .map_err(|e| format!("invoking {} for probe: {e}", compiler.path.display()))?;
    if !result.status.success() {
        return Err(format!(
            "{} probe failed: {}",
            compiler.path.display(),
            String::from_utf8_lossy(&result.stderr).trim()
        ));
    }
    let bytes = fs::read(&output).map_err(|e| format!("reading probe object: {e}"))?;
    if !object_matches_host(target, &bytes) {
        return Err(format!(
            "{} emitted an object incompatible with {}/{}",
            compiler.path.display(),
            env::consts::OS,
            env::consts::ARCH
        ));
    }
    Ok(())
}

/// Detect and smoke-verify a compatible host C99 compiler for C-shard builds.
/// Returns `Err` if no supported compiler (`clang`, `clang-cl` on Windows MSVC,
/// or `gcc`/`cc` on Unix) is present or passes the freestanding C99 probe.
pub(in crate::commands) fn detect_compiler() -> Result<DetectedCompiler, String> {
    let target = HostTarget::current();
    let target_triple = target.triple();
    let candidates = find_candidate_paths(target.platform);
    if candidates.is_empty() {
        return Err(format!(
            "no supported C compiler ({}) found on PATH",
            candidate_names(target.platform).join(", ")
        ));
    }
    let mut errors = Vec::new();
    for (name, path) in candidates {
        let ver_out = match compiler_command(&path).arg("--version").output() {
            Ok(out) if out.status.success() => {
                let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
                text.push('\n');
                text.push_str(&String::from_utf8_lossy(&out.stderr));
                text.trim().to_owned()
            }
            Ok(out) => {
                errors.push(format!(
                    "{} --version exited {}",
                    path.display(),
                    out.status
                ));
                continue;
            }
            Err(err) => {
                errors.push(format!("{} --version failed: {err}", path.display()));
                continue;
            }
        };
        let Some(flavor) = classify_compiler(target.platform, &name, &ver_out) else {
            errors.push(format!(
                "{} is not a supported C-shard compiler",
                path.display()
            ));
            continue;
        };
        for flags in flag_candidates(target, flavor) {
            let candidate = DetectedCompiler {
                path: path.clone(),
                flavor,
                target_triple: target_triple.clone(),
                version_output: ver_out.clone(),
                flags,
            };
            match smoke_verify_compiler(target, &candidate) {
                Ok(()) => return Ok(candidate),
                Err(err) => errors.push(err),
            }
        }
    }
    Err(format!(
        "no verified compatible C compiler found ({})",
        errors.join("; ")
    ))
}

pub(super) struct Cache {
    dir: PathBuf,
    compiler: DetectedCompiler,
    identity: Sha256,
}

impl Cache {
    #[cfg(test)]
    pub(super) fn new(dir: PathBuf) -> Result<Self, String> {
        let compiler = detect_compiler()?;
        Self::with_compiler(dir, compiler)
    }

    pub(super) fn with_compiler(dir: PathBuf, compiler: DetectedCompiler) -> Result<Self, String> {
        create_private_dir(&dir, true).map_err(|e| format!("creating object cache: {e}"))?;
        let mut identity = Sha256::new();
        identity.update(CACHE_KEY_DOMAIN);
        for part in [
            env::consts::ARCH,
            env::consts::OS,
            compiler.flavor.name(),
            compiler.target_triple.as_str(),
            compiler.version_output.as_str(),
        ] {
            update_len_prefixed(&mut identity, part.as_bytes());
        }
        update_len_prefixed(
            &mut identity,
            compiler.path.as_os_str().as_encoded_bytes(),
        );
        let mut file = fs::File::open(&compiler.path)
            .map_err(|e| format!("opening C compiler {}: {e}", compiler.path.display()))?;
        let mut hash = Sha256::new();
        std::io::copy(&mut file, &mut hash)
            .map_err(|e| format!("hashing C compiler {}: {e}", compiler.path.display()))?;
        identity.update(hash.finalize());
        for name in [
            "SDKROOT",
            "MACOSX_DEPLOYMENT_TARGET",
            "DEVELOPER_DIR",
            "ARCHFLAGS",
            "CPATH",
            "C_INCLUDE_PATH",
            #[cfg(windows)]
            "INCLUDE",
        ] {
            update_len_prefixed(
                &mut identity,
                env::var_os(name).unwrap_or_default().as_encoded_bytes(),
            );
        }
        Ok(Self {
            dir,
            compiler,
            identity,
        })
    }

    fn key(&self, source: &str, flags: &[String]) -> String {
        let mut hash = self.identity.clone();
        hash.update((flags.len() as u64).to_le_bytes());
        for flag in flags {
            update_len_prefixed(&mut hash, flag.as_bytes());
        }
        update_len_prefixed(&mut hash, source.as_bytes());
        format!("{:x}", hash.finalize())
    }

    pub(super) fn compile(&self, index: usize, source: &str) -> ShardOutcome {
        let key = self.key(source, &self.compiler.flags);
        let ext = self.compiler.object_extension();
        let object = self.dir.join(shard_object_filename(&key, ext));
        let sidecar_ext = format!("{ext}.sha256");
        let digest = object.with_extension(&sidecar_ext);
        if validate_cached_artifact(&object, &digest, &key) {
            return Ok((object, CacheDisposition::Hit));
        }
        let stage = TempDirGuard::create(&self.dir, C_SHARD_STAGING_PREFIX)?;
        let stage_path = strip_windows_verbatim(stage.path().to_path_buf());
        let input = stage_path.join("shard.c");
        let output = stage_path.join(format!("shard.{ext}"));
        fs::write(&input, source).map_err(|e| format!("writing C shard: {e}"))?;
        let result = compiler_command(&self.compiler.path)
            .args(self.compiler.compile_args(&input, &output))
            .output()
            .map_err(|e| {
                format!(
                    "invoking {} for shard {index}: {e}",
                    self.compiler.flavor.name()
                )
            })?;
        refuse_killed_compiler(result.status)?;
        if !result.status.success() {
            return Err(format!(
                "{} failed on shard {index}: {}",
                self.compiler.flavor.name(),
                String::from_utf8_lossy(&result.stderr)
            ));
        }
        let bytes = fs::read(&output).map_err(|e| format!("reading C object: {e}"))?;
        if bytes.is_empty() {
            return Err(format!("empty object for shard {index}"));
        }
        let sidecar = stage_path.join(format!("shard.{sidecar_ext}"));
        fs::write(&sidecar, format!("{key} {}\n", sha256_hex(&bytes)))
            .and_then(|()| fs::rename(output, &object))
            .and_then(|()| fs::rename(sidecar, &digest))
            .map_err(|e| format!("publishing C shard {index}: {e}"))?;
        if !validate_cached_artifact(&object, &digest, &key) {
            return Err(format!("invalid published C shard {index}"));
        }
        Ok((object, CacheDisposition::Miss))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn c_object_hits_skip_compilation_and_reject_corruption() {
        let root = TempDirGuard::create(&env::temp_dir(), "fn64-c-object-test").unwrap();
        let mut cache = Cache::new(root.path().into()).unwrap();
        let source = "int example(void) { return 3; }";
        let flags = cache.compiler.flags.clone();
        let key = cache.key(source, &flags);
        assert_ne!(key, cache.key(source, &["-O1".to_owned()]));
        assert_ne!(key, cache.key("int x;", &flags));
        let (object, disposition) = cache.compile(0, source).unwrap();
        assert_eq!(disposition, CacheDisposition::Miss);
        let compiler_path = std::mem::take(&mut cache.compiler.path);
        assert_eq!(
            cache.compile(1, source).unwrap(),
            (object.clone(), CacheDisposition::Hit)
        );
        cache.compiler.path = compiler_path;
        fs::write(&object, b"bad").unwrap();
        assert_eq!(cache.compile(0, source).unwrap().1, CacheDisposition::Miss);
        let sidecar_ext = format!("{}.sha256", cache.compiler.object_extension());
        fs::write(object.with_extension(&sidecar_ext), "bad").unwrap();
        assert_eq!(cache.compile(0, source).unwrap().1, CacheDisposition::Miss);
        cache.identity.update(b"different compiler");
        assert_ne!(key, cache.key(source, &flags));
    }

    #[test]
    fn compiler_command_strips_flag_injecting_env_vars_and_hashes_version() {
        let cmd = compiler_command(Path::new("/usr/bin/clang"));
        let envs: Vec<_> = cmd.get_envs().collect();
        for stripped in STRIPPED_COMPILER_ENV_VARS {
            assert!(
                envs.iter()
                    .any(|(k, v)| *k == std::ffi::OsStr::new(stripped) && v.is_none()),
                "compiler_command must explicitly remove {stripped}"
            );
        }

        let root = TempDirGuard::create(&env::temp_dir(), "fn64-c-version-key-test").unwrap();
        let detected = detect_compiler().unwrap();
        let mut alt_version = detected.clone();
        alt_version.version_output = format!("{}\n(wrapped compiler v2)", detected.version_output);
        let mut alt_triple = detected.clone();
        alt_triple.target_triple = "x86_64-unknown-linux-gnu".to_owned();
        if alt_triple.target_triple == detected.target_triple {
            alt_triple.target_triple = "aarch64-unknown-linux-gnu".to_owned();
        }

        let cache_a = Cache::with_compiler(root.path().into(), detected.clone()).unwrap();
        let cache_b = Cache::with_compiler(root.path().into(), alt_version).unwrap();
        let cache_c = Cache::with_compiler(root.path().into(), alt_triple).unwrap();
        let source = "int example(void) { return 7; }";
        let key_a = cache_a.key(source, &detected.flags);
        let key_b = cache_b.key(source, &detected.flags);
        let key_c = cache_c.key(source, &detected.flags);
        assert_ne!(
            key_a, key_b,
            "different compiler --version outputs (e.g. wrapper/ccache upgrade) must separate cache keys"
        );
        assert_ne!(
            key_a, key_c,
            "different target triples must separate cache keys"
        );
    }

    #[test]
    fn compiler_classification_and_flags_cover_macos_linux_and_windows_matrix() {
        // macOS Apple Clang
        assert_eq!(
            classify_compiler(
                HostPlatform::MacOs,
                "clang",
                "Apple clang version 21.0.0 (clang-2100.5.3.3)"
            ),
            Some(CompilerFlavor::Clang)
        );
        let mac_flags = flag_candidates(
            HostTarget {
                platform: HostPlatform::MacOs,
                arch: "aarch64",
            },
            CompilerFlavor::Clang,
        );
        assert!(mac_flags[0].iter().any(|f| f == "--no-default-config"));
        assert!(!mac_flags[1].iter().any(|f| f == "--no-default-config"));

        // Linux GCC and Clang (GCC must never receive --no-default-config)
        assert_eq!(
            classify_compiler(
                HostPlatform::LinuxUnix,
                "cc",
                "cc (Ubuntu 13.2.0) 13.2.0\nCopyright (C) Free Software Foundation, Inc."
            ),
            Some(CompilerFlavor::Gcc)
        );
        let linux_gcc = flag_candidates(
            HostTarget {
                platform: HostPlatform::LinuxUnix,
                arch: "x86_64",
            },
            CompilerFlavor::Gcc,
        );
        assert_eq!(linux_gcc.len(), 1);
        assert!(!linux_gcc[0].iter().any(|f| f == "--no-default-config"));
        assert!(linux_gcc[0].iter().any(|f| f == "-std=c99"));
        assert!(linux_gcc[0].iter().any(|f| f == "-funwind-tables"));

        // Windows MSVC: accept clang.exe and clang-cl.exe, NEVER cl.exe or gcc.exe
        assert_eq!(
            classify_compiler(HostPlatform::WindowsMsvc, "cl.exe", "Microsoft (R) C/C++"),
            None
        );
        assert_eq!(
            classify_compiler(
                HostPlatform::WindowsMsvc,
                "gcc.exe",
                "gcc (MinGW-W64) 13.2.0 Free Software Foundation"
            ),
            None
        );
        assert_eq!(
            classify_compiler(
                HostPlatform::WindowsMsvc,
                "clang.exe",
                "clang version 19.1.0\nTarget: x86_64-pc-windows-msvc"
            ),
            Some(CompilerFlavor::Clang)
        );
        assert_eq!(
            classify_compiler(
                HostPlatform::WindowsMsvc,
                "clang-cl.exe",
                "clang version 19.1.0\nTarget: x86_64-pc-windows-msvc"
            ),
            Some(CompilerFlavor::ClangCl)
        );
        let win_msvc_clang = flag_candidates(
            HostTarget {
                platform: HostPlatform::WindowsMsvc,
                arch: "x86_64",
            },
            CompilerFlavor::Clang,
        );
        assert_eq!(win_msvc_clang[0][0], "--target=x86_64-pc-windows-msvc");
        let win_msvc_clang_cl = flag_candidates(
            HostTarget {
                platform: HostPlatform::WindowsMsvc,
                arch: "x86_64",
            },
            CompilerFlavor::ClangCl,
        );
        assert_eq!(win_msvc_clang_cl[0][0], "--target=x86_64-pc-windows-msvc");
        assert!(win_msvc_clang_cl[0].iter().any(|f| f == "/O2"));
        assert!(win_msvc_clang_cl[0].iter().any(|f| f == "/c"));
        assert!(!win_msvc_clang_cl[0].iter().any(|f| f == "-O2"));
        let clang_cl = DetectedCompiler {
            path: PathBuf::from("clang-cl.exe"),
            flavor: CompilerFlavor::ClangCl,
            target_triple: "x86_64-pc-windows-msvc".to_owned(),
            version_output: "clang version 19.1.0".to_owned(),
            flags: win_msvc_clang_cl[0].clone(),
        };
        let args = clang_cl.compile_args(Path::new("shard.c"), Path::new("shard.obj"));
        assert!(args.iter().any(|a| a == "/Foshard.obj"));
        assert!(!args.iter().any(|a| a == "-o"));

        // Windows gnullvm: accept clang.exe targeting windows-gnu, reject clang-cl.exe
        assert_eq!(
            classify_compiler(HostPlatform::WindowsGnu, "clang-cl.exe", "clang version 19.1.0"),
            None
        );
        let win_gnu_clang = flag_candidates(
            HostTarget {
                platform: HostPlatform::WindowsGnu,
                arch: "x86_64",
            },
            CompilerFlavor::Clang,
        );
        assert_eq!(win_gnu_clang[0][0], "--target=x86_64-pc-windows-gnu");
    }

    #[test]
    fn object_magic_validation_rejects_mismatched_formats_and_architectures() {
        let mac_arm64 = HostTarget {
            platform: HostPlatform::MacOs,
            arch: "aarch64",
        };
        let mac_x64 = HostTarget {
            platform: HostPlatform::MacOs,
            arch: "x86_64",
        };
        let linux_x64 = HostTarget {
            platform: HostPlatform::LinuxUnix,
            arch: "x86_64",
        };
        let linux_arm64 = HostTarget {
            platform: HostPlatform::LinuxUnix,
            arch: "aarch64",
        };
        let win64 = HostTarget {
            platform: HostPlatform::WindowsMsvc,
            arch: "x86_64",
        };
        let win_arm = HostTarget {
            platform: HostPlatform::WindowsMsvc,
            arch: "aarch64",
        };

        let mut macho_arm64 = [0u8; 8];
        macho_arm64[..4].copy_from_slice(&0xfeed_facfu32.to_le_bytes());
        macho_arm64[4..8].copy_from_slice(&0x0100_000cu32.to_le_bytes());

        let mut macho_x64 = [0u8; 8];
        macho_x64[..4].copy_from_slice(&0xfeed_facfu32.to_le_bytes());
        macho_x64[4..8].copy_from_slice(&0x0100_0007u32.to_le_bytes());

        let mut macho_be = [0u8; 8];
        macho_be[..4].copy_from_slice(&0xcffa_edfeu32.to_le_bytes());
        macho_be[4..8].copy_from_slice(&0x0100_000cu32.to_le_bytes());

        let make_elf = |class: u8, data: u8, machine: u16| {
            let mut h = [0u8; 20];
            h[..4].copy_from_slice(b"\x7fELF");
            h[4] = class;
            h[5] = data;
            h[18..20].copy_from_slice(&machine.to_le_bytes());
            h
        };
        let elf_x64 = make_elf(2, 1, 0x003e);
        let elf_arm64 = make_elf(2, 1, 0x00b7);
        let elf32_x64 = make_elf(1, 1, 0x003e);
        let elf_be_x64 = make_elf(2, 2, 0x003e);

        let coff_x64 = [0x64, 0x86, 0x01, 0x00];
        let coff_arm64 = [0x64, 0xaa, 0x01, 0x00];

        // Exact Mach-O architecture checks (reject cross-arch and big-endian Mach-O)
        assert!(object_matches_host(mac_arm64, &macho_arm64));
        assert!(!object_matches_host(mac_arm64, &macho_x64));
        assert!(!object_matches_host(mac_arm64, &macho_be));
        assert!(!object_matches_host(mac_arm64, &elf_arm64));
        assert!(object_matches_host(mac_x64, &macho_x64));
        assert!(!object_matches_host(mac_x64, &macho_arm64));

        // Exact ELF64 LE architecture checks (reject cross-arch, 32-bit, and big-endian ELF)
        assert!(object_matches_host(linux_x64, &elf_x64));
        assert!(!object_matches_host(linux_x64, &elf_arm64));
        assert!(!object_matches_host(linux_x64, &elf32_x64));
        assert!(!object_matches_host(linux_x64, &elf_be_x64));
        assert!(!object_matches_host(linux_x64, &coff_x64));
        assert!(object_matches_host(linux_arm64, &elf_arm64));
        assert!(!object_matches_host(linux_arm64, &elf_x64));

        // Exact COFF architecture checks
        assert!(object_matches_host(win64, &coff_x64));
        assert!(!object_matches_host(win64, &coff_arm64));
        assert!(object_matches_host(win_arm, &coff_arm64));
        assert!(!object_matches_host(win_arm, &macho_arm64));
    }
}
