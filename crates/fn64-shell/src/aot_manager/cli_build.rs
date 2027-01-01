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

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Summary {
    pub functions: Option<u64>,
    pub native_percent: Option<f64>,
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
    shard_backend: Option<&'static str>,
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
            shard_backend,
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
        let sha = &image.sha256;
        let cache = &self.cache;
        let _build = lock(cache, sha, BUILD_LOCK)?;
        let dir = cache.dir(sha);
        let executable = cache.executable(sha);
        let summary_file = dir.join("summary.json");
        let expected = cache.identity_for(sha);
        if (resume || self.shared) && cache.intact_exact(sha, &expected).is_some() {
            let summary = std::fs::read(summary_file)
                .ok()
                .and_then(|data| serde_json::from_slice(&data).ok())
                .unwrap_or_default();
            return Ok(Output {
                executable,
                summary,
                resumed: true,
            });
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
        if let Some(backend) = self.shard_backend {
            command.args(["--shard-backend", backend]);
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
                Some(BuildLine::Finished(record)) => {
                    let data: serde_json::Value = serde_json::from_str(&line)?;
                    summary.functions = data["functions"].as_u64();
                    summary.native_percent = data["native_words"]
                        .as_f64()
                        .zip(data["staged_words"].as_f64())
                        .filter(|(_, n)| *n > 0.)
                        .map(|(v, n)| 100. * v / n);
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
        cache.stage_with_provenance(&out, identity, build_secs, phase_timings, provenance)?;
        let _publish = lock(cache, sha, PUBLISH_LOCK)?;
        if self.shared && cache.has_working_native(sha, &expected, None).is_some() {
            cache.commit_refresh(sha, &out)?;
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
