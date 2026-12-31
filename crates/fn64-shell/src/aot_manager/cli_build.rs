//! Synchronous builds use the desktop compiler, identities and publish locks.
use super::*;
use std::io;
use std::process::Stdio;

pub(crate) fn expected_revision() -> Option<&'static str> {
    engine_revision().or(option_env!("FN64_BUILD_SHA"))
}

fn locate(paths: &ProfilePaths) -> Result<Engine, String> {
    let rev = expected_revision().ok_or("This build has no revision stamp.")?;
    let sibling = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = sibling.parent().ok_or("Cannot locate fn64.")?;
    let root = paths.aot_engine_dir();
    let installed = root.join(rev);
    let engine = if installed.join(ENGINE_MANIFEST).is_file() {
        Engine::open(&root, rev)?
    } else {
        Engine::open_dir(dir.to_owned(), rev)?
    };
    if !engine.discover_bin.is_file() || !engine.shell_jsonl.is_file() {
        return Err("Native compiler or desktop libraries missing. Reinstall the engine.".into());
    }
    Ok(engine)
}

pub(crate) fn revision(paths: &ProfilePaths) -> Result<String, String> {
    locate(paths)?;
    Ok(expected_revision().unwrap().to_owned())
}

pub(crate) fn status(paths: &ProfilePaths, sha: &str) -> &'static str {
    let Some(rev) = expected_revision() else {
        return "unavailable";
    };
    let cache = Cache::new(paths.aot_cache_dir(), rev);
    match cache.standing(sha) {
        Standing::Missing => "missing",
        Standing::Stale => "outdated",
        Standing::Untried => "awaiting trial",
        Standing::Declined => "disabled",
        Standing::Failed(_) => "failed",
        _ => "ready",
    }
}

fn lock(cache: &Cache, sha: &str, file: &str) -> io::Result<File> {
    let guard = cache.lock_file(sha, file)?;
    guard
        .try_lock()
        .map_err(|e| io::Error::other(format!("Native game is busy: {e}")))?;
    Ok(guard)
}

pub(crate) fn prune(dir: &Path) -> io::Result<()> {
    let sha = dir.file_name().unwrap().to_str().unwrap();
    let cache = Cache::new(dir.parent().unwrap().to_owned(), "");
    let _build = lock(&cache, sha, BUILD_LOCK)?;
    let _publish = lock(&cache, sha, PUBLISH_LOCK)?;
    for file in [
        cache.executable(sha),
        cache.receipt(sha),
        cache.failure(sha),
        cache.crashed_file(sha),
        cache.trial_file(sha),
        dir.join("build.log"),
        dir.join("trial.log"),
        dir.join("summary.json"),
    ] {
        if file.symlink_metadata().is_ok_and(|m| m.is_file()) {
            remove_if_there(&file)?;
        }
    }
    if cache
        .refresh_dir(sha)
        .symlink_metadata()
        .is_ok_and(|m| m.is_dir())
    {
        for file in [
            cache.refresh_executable(sha),
            cache.refresh_receipt(sha),
            cache.refresh_trial_file(sha),
        ] {
            remove_if_there(&file)?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum RequestedShardBackend {
    #[default]
    Auto,
    C,
    Rust,
}

impl RequestedShardBackend {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::C => "c",
            Self::Rust => "rust",
        }
    }
}

pub(crate) fn resolve_requested_shard_backend(
    cli: Option<&str>,
    env_value: Option<&std::ffi::OsStr>,
) -> Result<RequestedShardBackend, String> {
    if let Some(raw) = cli {
        return parse_shard_backend_value("--shard-backend", raw);
    }
    let Some(raw) = env_value else {
        return Ok(RequestedShardBackend::Auto);
    };
    let text = raw
        .to_str()
        .ok_or_else(|| "FN64_SHARD_BACKEND is not valid UTF-8".to_owned())?;
    parse_shard_backend_value("FN64_SHARD_BACKEND", text)
}

fn parse_shard_backend_value(source: &str, text: &str) -> Result<RequestedShardBackend, String> {
    match text.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok(RequestedShardBackend::Auto),
        "c" => Ok(RequestedShardBackend::C),
        "rust" => Ok(RequestedShardBackend::Rust),
        _ => Err(format!(
            "{source} must be one of auto, c, or rust, got {text:?}"
        )),
    }
}

fn cached_backend_matches(
    requested: RequestedShardBackend,
    cached_backend: Option<&str>,
) -> bool {
    match requested {
        RequestedShardBackend::Auto => true,
        RequestedShardBackend::C => cached_backend == Some("c"),
        RequestedShardBackend::Rust => cached_backend == Some("rust"),
    }
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Summary {
    pub functions: Option<u64>,
    pub native_percent: Option<f64>,
    /// Local build metadata recording which shard backend compiled this output
    /// (`"c"` or `"rust"`). Strictly local and excluded from netplay
    /// `ProgramArtifactIdentity`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shard_backend: Option<String>,
    /// SHA-256 digest of the published executable that `shard_backend`
    /// describes. Explicit `--shard-backend c|rust` only trusts backend
    /// metadata whose bound digest matches the active executable receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable_sha256: Option<String>,
    /// Digest-bound local backend records (`executable_sha256 -> "c"|"rust"`),
    /// retaining both the active build and any staged `refresh/` build so
    /// shared-cache refresh promotion preserves exact backend provenance
    /// without altering `ProgramArtifactIdentity` or `aot_manager.rs`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub backend_by_executable_sha256: std::collections::BTreeMap<String, String>,
}

impl Summary {
    /// Return the shard backend bound to `executable_sha256`, or `None` if no
    /// metadata matches that exact published executable digest.
    pub(crate) fn verified_shard_backend(&self, executable_sha256: &str) -> Option<&str> {
        if let Some(backend) = self.backend_by_executable_sha256.get(executable_sha256) {
            return Some(backend.as_str());
        }
        if self.executable_sha256.as_deref() == Some(executable_sha256) {
            return self.shard_backend.as_deref();
        }
        None
    }

    fn bind_executable(&mut self, executable_sha256: String) {
        self.executable_sha256 = Some(executable_sha256.clone());
        if let Some(backend) = self.shard_backend.clone() {
            self.backend_by_executable_sha256
                .insert(executable_sha256, backend);
        }
    }
}

pub(crate) struct Output {
    pub executable: PathBuf,
    pub summary: Summary,
    pub resumed: bool,
}

pub(crate) struct Compiler {
    cache: Cache,
    engine: Engine,
    jobs: usize,
    cli_shard_backend: Option<&'static str>,
    requested_shard_backend: RequestedShardBackend,
    shared: bool,
}

impl Compiler {
    pub(crate) fn open(
        paths: &ProfilePaths,
        root: Option<&Path>,
        jobs: usize,
    ) -> Result<Self, String> {
        Self::open_with_shard_backend(paths, root, jobs, None)
    }

    pub(crate) fn open_with_shard_backend(
        paths: &ProfilePaths,
        root: Option<&Path>,
        jobs: usize,
        shard_backend: Option<&'static str>,
    ) -> Result<Self, String> {
        let env_value = std::env::var_os("FN64_SHARD_BACKEND");
        Self::open_with_shard_backend_and_env(paths, root, jobs, shard_backend, env_value.as_deref())
    }

    pub(crate) fn open_with_shard_backend_and_env(
        paths: &ProfilePaths,
        root: Option<&Path>,
        jobs: usize,
        shard_backend: Option<&'static str>,
        env_value: Option<&std::ffi::OsStr>,
    ) -> Result<Self, String> {
        let requested_shard_backend = resolve_requested_shard_backend(shard_backend, env_value)?;
        let engine = locate(paths)?;
        let cache = Cache::new(
            std::path::absolute(
                root.map(Path::to_owned)
                    .unwrap_or_else(|| paths.aot_cache_dir()),
            )
            .map_err(|e| e.to_string())?,
            expected_revision().unwrap(),
        );
        Ok(Self {
            cache,
            engine,
            jobs,
            cli_shard_backend: shard_backend,
            requested_shard_backend,
            shared: root.is_none(),
        })
    }

    pub(crate) fn compile_with_provenance(
        &self,
        image: &fn64_rom_intake::NormalizedRomImage,
        provenance: Option<NativeBuildProvenance>,
        resume: bool,
        progress: impl Fn(&str),
    ) -> Result<Output, Box<dyn std::error::Error>> {
        let env_value = std::env::var_os("FN64_SHARD_BACKEND");
        self.compile_with_provenance_and_env(
            image,
            provenance,
            resume,
            env_value.as_deref(),
            progress,
        )
    }

    pub(crate) fn compile_with_provenance_and_env(
        &self,
        image: &fn64_rom_intake::NormalizedRomImage,
        provenance: Option<NativeBuildProvenance>,
        resume: bool,
        env_value: Option<&std::ffi::OsStr>,
        progress: impl Fn(&str),
    ) -> Result<Output, Box<dyn std::error::Error>> {
        // Validate explicit `--shard-backend` / `FN64_SHARD_BACKEND` BEFORE any
        // cached executable can be reused.
        let requested_backend = if self.cli_shard_backend.is_some() || env_value.is_some() {
            resolve_requested_shard_backend(self.cli_shard_backend, env_value)?
        } else {
            self.requested_shard_backend
        };
        let sha = &image.sha256;
        let cache = &self.cache;
        let _build = lock(cache, sha, BUILD_LOCK)?;
        let dir = cache.dir(sha);
        let executable = cache.executable(sha);
        let summary_file = dir.join("summary.json");
        let expected = cache.identity_for(sha);
        if let Some(receipt) = (resume || self.shared)
            .then(|| cache.intact_exact(sha, &expected))
            .flatten()
        {
            let mut summary: Summary = std::fs::read(&summary_file)
                .ok()
                .and_then(|data| serde_json::from_slice(&data).ok())
                .unwrap_or_default();
            let verified_backend = summary
                .verified_shard_backend(&receipt.executable_sha256)
                .map(str::to_owned);
            if cached_backend_matches(requested_backend, verified_backend.as_deref()) {
                summary.shard_backend = verified_backend;
                summary.executable_sha256 = Some(receipt.executable_sha256);
                return Ok(Output {
                    executable,
                    summary,
                    resumed: true,
                });
            }
        }
        if !self.shared && executable.exists() && cache.read_receipt(sha).is_none() {
            return Err(
                "Output exists without a build receipt. Choose another --out directory.".into(),
            );
        }
        self.engine.check_space(&dir)?;
        let staging = Staging::create(&dir)?;
        let out = staging.0.join(native_executable_name("game"));
        let rom = staging.0.join("input.z64");
        std::fs::write(&rom, &image.bytes)?;
        let store = cache.observed_dir(sha);
        let observed = expected
            .observed_plan_digest
            .0
            .is_some()
            .then_some(store.as_path());
        let mut command = self.engine.configure(
            Command::new(&self.engine.discover_bin),
            &expected,
            &rom,
            &out,
            &staging.0,
            observed,
            self.jobs,
        );
        if requested_backend != RequestedShardBackend::Auto || self.cli_shard_backend.is_some() {
            command.args(["--shard-backend", requested_backend.as_str()]);
        }
        progress("Discovering functions");
        let compile_started = Instant::now();
        let mut compiling_started: Option<Instant> = None;
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(File::create(staging.0.join("compiler.log"))?)
            .spawn()?;
        let mut result = None;
        let mut summary = Summary::default();
        for line in BufReader::new(child.stdout.take().unwrap())
            .lines()
            .map_while(Result::ok)
        {
            match BuildLine::parse(&line) {
                Some(BuildLine::Compiling) => {
                    compiling_started.get_or_insert_with(Instant::now);
                    progress("Compiling native code");
                }
                Some(BuildLine::Linking) => {
                    compiling_started.get_or_insert_with(Instant::now);
                    progress("Linking native binary");
                }
                Some(BuildLine::Finished(record)) => {
                    let data: serde_json::Value = serde_json::from_str(&line)?;
                    summary.functions = data["functions"].as_u64();
                    summary.native_percent = data["native_words"]
                        .as_f64()
                        .zip(data["staged_words"].as_f64())
                        .filter(|(_, n)| *n > 0.)
                        .map(|(v, n)| 100. * v / n);
                    summary.shard_backend = data
                        .get("shard_backend")
                        .and_then(|v| v.as_str())
                        .map(str::to_owned);
                    result = Some(record);
                }
                None => {}
            }
        }
        let status = child.wait()?;
        let compile_finished = Instant::now();
        let (identity, build_secs, phase_timings) = match result {
            Some(BuildRecord::Built {
                identity,
                rom_sha256,
                dirty,
                build_secs,
                phase_timings,
            }) if status.success() => {
                if identity != expected || rom_sha256 != *sha || dirty != "false" {
                    return Err("Compiler identity mismatch. Reinstall the matching engine.".into());
                }
                let measured = BuildPhaseTimings {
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
                (identity, build_secs, Some(measured))
            }
            Some(BuildRecord::Refused { reason }) => {
                return Err(format!("Cannot compile this ROM: {}", reason.replace('_', " ")).into())
            }
            _ => {
                replace_file(&staging.0.join("compiler.log"), &dir.join("build.log"))?;
                return Err(format!(
                    "Native build failed. See {}",
                    dir.join("build.log").display()
                )
                .into());
            }
        };
        progress("Saving executable");
        let built_executable_sha256 = hex_digest(&std::fs::read(&out)?);
        summary.bind_executable(built_executable_sha256.clone());
        cache.stage_with_provenance(&out, identity, build_secs, phase_timings, provenance)?;
        let _publish = lock(cache, sha, PUBLISH_LOCK)?;
        if self.shared && cache.has_working_native(sha, &expected, None).is_some() {
            let active_sha = cache.read_receipt(sha).map(|r| r.executable_sha256);
            cache.commit_refresh(sha, &out)?;
            // Preserve active build metadata while binding the staged refresh
            // executable digest -> shard_backend so promotion stays bound.
            let mut persisted: Summary = std::fs::read(&summary_file)
                .ok()
                .and_then(|data| serde_json::from_slice(&data).ok())
                .unwrap_or_default();
            if let (Some(ref active), Some(active_backend)) =
                (&active_sha, persisted.verified_shard_backend(active_sha.as_deref().unwrap_or("")).map(str::to_owned))
            {
                persisted
                    .backend_by_executable_sha256
                    .insert(active.clone(), active_backend);
            }
            if let Some(ref backend) = summary.shard_backend {
                persisted
                    .backend_by_executable_sha256
                    .insert(built_executable_sha256.clone(), backend.clone());
            }
            persisted.backend_by_executable_sha256.retain(|digest, _| {
                digest == &built_executable_sha256 || active_sha.as_deref() == Some(digest.as_str())
            });
            let summary_tmp = staging.0.join("summary.json");
            std::fs::write(&summary_tmp, serde_json::to_vec(&persisted)?)?;
            replace_file(&summary_tmp, &summary_file)?;
            return Ok(Output {
                executable: cache.refresh_executable(sha),
                summary,
                resumed: false,
            });
        }
        if self.shared {
            cache.commit(sha, &out)?;
        } else {
            replace_file(&out, &executable)?;
            replace_file(&staged_receipt(&out), &cache.receipt(sha))?;
        }
        let summary_tmp = staging.0.join("summary.json");
        std::fs::write(&summary_tmp, serde_json::to_vec(&summary)?)?;
        replace_file(&summary_tmp, &summary_file)?;
        Ok(Output {
            executable,
            summary,
            resumed: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn shard_backend_validation_and_cache_reuse_policy() {
        assert_eq!(
            resolve_requested_shard_backend(None, None).unwrap(),
            RequestedShardBackend::Auto
        );
        assert_eq!(
            resolve_requested_shard_backend(None, Some(OsStr::new("c"))).unwrap(),
            RequestedShardBackend::C
        );
        assert_eq!(
            resolve_requested_shard_backend(None, Some(OsStr::new(" RUST "))).unwrap(),
            RequestedShardBackend::Rust
        );
        assert_eq!(
            resolve_requested_shard_backend(Some("c"), Some(OsStr::new("invalid"))).unwrap(),
            RequestedShardBackend::C
        );
        for bad in ["", "bogus", "gcc", "clang"] {
            assert!(
                resolve_requested_shard_backend(None, Some(OsStr::new(bad))).is_err(),
                "FN64_SHARD_BACKEND={bad:?} must be rejected"
            );
        }

        // `auto` may reuse any verified valid build (c, rust, or legacy None).
        assert!(cached_backend_matches(RequestedShardBackend::Auto, Some("c")));
        assert!(cached_backend_matches(RequestedShardBackend::Auto, Some("rust")));
        assert!(cached_backend_matches(RequestedShardBackend::Auto, None));

        // Explicit `c` or `rust` requires a matching recorded backend.
        assert!(cached_backend_matches(RequestedShardBackend::C, Some("c")));
        assert!(!cached_backend_matches(RequestedShardBackend::C, Some("rust")));
        assert!(!cached_backend_matches(RequestedShardBackend::C, None));
        assert!(cached_backend_matches(RequestedShardBackend::Rust, Some("rust")));
        assert!(!cached_backend_matches(RequestedShardBackend::Rust, Some("c")));
        assert!(!cached_backend_matches(RequestedShardBackend::Rust, None));

        // Unbound or digest-mismatched summary metadata must NOT be trusted.
        let legacy_unbound = Summary {
            shard_backend: Some("rust".to_owned()),
            executable_sha256: None,
            ..Summary::default()
        };
        assert_eq!(legacy_unbound.verified_shard_backend("sha-a"), None);

        let mut bound = Summary {
            shard_backend: Some("rust".to_owned()),
            ..Summary::default()
        };
        bound.bind_executable("sha-rust".to_owned());
        assert_eq!(bound.verified_shard_backend("sha-rust"), Some("rust"));
        assert_eq!(bound.verified_shard_backend("sha-c"), None);
        bound
            .backend_by_executable_sha256
            .insert("sha-c".to_owned(), "c".to_owned());
        assert_eq!(bound.verified_shard_backend("sha-c"), Some("c"));
    }
}
