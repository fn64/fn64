//! C objects contain no Rust metadata. Their inputs are the emitted C, the
//! target compiler and its flags, independent of the final driver's rlibs.
use super::{
    create_private_dir, refuse_killed_compiler, sha256_hex, update_len_prefixed,
    validate_cached_artifact, CacheDisposition, ShardOutcome, TempDirGuard,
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

const CACHE_KEY_DOMAIN: &[u8] = b"fn64-c-object-v2";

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
            let triple = format!("--target={}-pc-windows-msvc", target.arch);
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
            let triple = format!("--target={}-pc-windows-msvc", target.arch);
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
            let triple = format!("--target={}-pc-windows-gnu", target.arch);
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
/// and architecture so a misconfigured cross-compiler is never accepted.
fn object_matches_host(target: HostTarget, bytes: &[u8]) -> bool {
    if bytes.len() < 4 {
        return false;
    }
    match target.platform {
        HostPlatform::MacOs => {
            let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            // MH_MAGIC_64 (0xfeedfacf) or MH_CIGAM_64 (0xcffaedfe).
            magic == 0xfeed_facf || magic == 0xcffa_edfe
        }
        HostPlatform::LinuxUnix => &bytes[..4] == b"\x7fELF",
        HostPlatform::WindowsMsvc | HostPlatform::WindowsGnu => {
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
    let result = Command::new(&compiler.path)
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
    let candidates = find_candidate_paths(target.platform);
    if candidates.is_empty() {
        return Err(format!(
            "no supported C compiler ({}) found on PATH",
            candidate_names(target.platform).join(", ")
        ));
    }
    let mut errors = Vec::new();
    for (name, path) in candidates {
        let ver_out = match Command::new(&path).arg("--version").output() {
            Ok(out) if out.status.success() => {
                let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
                text.push('\n');
                text.push_str(&String::from_utf8_lossy(&out.stderr));
                text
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
        for part in [env::consts::ARCH, env::consts::OS, compiler.flavor.name()] {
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
            "CCC_OVERRIDE_OPTIONS",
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
        let object = self.dir.join(format!("fn64_shard_{key}.{ext}"));
        let sidecar_ext = format!("{ext}.sha256");
        let digest = object.with_extension(&sidecar_ext);
        if validate_cached_artifact(&object, &digest, &key) {
            return Ok((object, CacheDisposition::Hit));
        }
        let stage = TempDirGuard::create(&self.dir, ".staging")?;
        let stage_path = strip_windows_verbatim(stage.path().to_path_buf());
        let input = stage_path.join("shard.c");
        let output = stage_path.join(format!("shard.{ext}"));
        fs::write(&input, source).map_err(|e| format!("writing C shard: {e}"))?;
        let result = Command::new(&self.compiler.path)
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
    fn object_magic_validation_rejects_mismatched_formats() {
        let mac = HostTarget {
            platform: HostPlatform::MacOs,
            arch: "aarch64",
        };
        let linux = HostTarget {
            platform: HostPlatform::LinuxUnix,
            arch: "x86_64",
        };
        let win64 = HostTarget {
            platform: HostPlatform::WindowsMsvc,
            arch: "x86_64",
        };
        let win_arm = HostTarget {
            platform: HostPlatform::WindowsMsvc,
            arch: "aarch64",
        };
        let macho64 = [0xcf, 0xfa, 0xed, 0xfe];
        let elf = [0x7f, b'E', b'L', b'F'];
        let coff_x64 = [0x64, 0x86, 0x01, 0x00];
        let coff_arm64 = [0x64, 0xaa, 0x01, 0x00];

        assert!(object_matches_host(mac, &macho64));
        assert!(!object_matches_host(mac, &elf));
        assert!(object_matches_host(linux, &elf));
        assert!(!object_matches_host(linux, &coff_x64));
        assert!(object_matches_host(win64, &coff_x64));
        assert!(!object_matches_host(win64, &coff_arm64));
        assert!(object_matches_host(win_arm, &coff_arm64));
        assert!(!object_matches_host(win_arm, &macho64));
    }
}
