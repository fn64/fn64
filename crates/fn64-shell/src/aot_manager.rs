//! Compiles ROMs to native code on this machine and finds the results.
//!
//! A native game is this shell linked with one ROM's generated code
//! ([`crate::native_program`]). The builder is `fn64-discover build-aot-probe
//! --host shell`, run as a disposable subprocess from a prebuilt *engine*
//! directory that `scripts/install-desktop-app.sh` publishes per revision, so
//! compiling a game needs `rustc` and a linker but neither Cargo nor a checkout.
//!
//! ```text
//! aot-engine/<revision>/{fn64-discover, shell.jsonl, engine.json, target/}
//! aot-cache/<rom sha256>/fn64-<rom sha256>        the native game
//! aot-cache/<rom sha256>/fn64-<rom sha256>.json   its receipt, written last
//! ```
//!
//! The executable contains code derived from the user's own ROM: these
//! directories are private and nothing here may be distributed.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::profile_paths::ProfilePaths;

const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const RECEIPT_SCHEMA: &str = "fn64.native-game.v1";
const BUILDER: &str = "fn64-discover";
const HOST_RECORDS: &str = "shell.jsonl";
const ENGINE_MANIFEST: &str = "engine.json";

/// The engine this process belongs to; `None` for a build nothing stamped,
/// which can neither compile games nor trust compiled ones.
pub fn engine_revision() -> Option<&'static str> {
    std::str::from_utf8(crate::ENGINE_REVISION)
        .ok()
        .filter(|revision| !revision.is_empty())
}

/// SHA-256 (hex) of a ROM's normalized bytes, whatever its byte order on disk.
pub fn rom_sha256(rom: &Path) -> Result<String, String> {
    RomImage::read(rom).map(|image| image.sha256)
}

/// One read of a ROM file. A build digests and compiles these bytes, never the
/// path again, so replacing the file cannot file one game under another.
struct RomImage {
    bytes: Vec<u8>,
    sha256: String,
}

impl RomImage {
    fn read(rom: &Path) -> Result<Self, String> {
        let image = fn64_rom_intake::ingest_rom_file(rom).map_err(|error| error.to_string())?;
        Ok(Self {
            sha256: hex_digest(&image.bytes),
            bytes: image.bytes,
        })
    }
}

fn hex_digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    schema: String,
    engine_revision: String,
    executable_sha256: String,
    build_secs: f64,
}

/// Finished native games for one engine revision.
#[derive(Clone)]
struct Cache {
    root: PathBuf,
    revision: String,
}

impl Cache {
    fn dir(&self, sha: &str) -> PathBuf {
        self.root.join(sha)
    }

    fn executable(&self, sha: &str) -> PathBuf {
        self.dir(sha).join(format!("fn64-{sha}"))
    }

    fn receipt(&self, sha: &str) -> PathBuf {
        self.dir(sha).join(format!("fn64-{sha}.json"))
    }

    /// The native game for `sha`, if this engine built it and it is intact.
    fn lookup(&self, sha: &str) -> Option<PathBuf> {
        let receipt: Receipt =
            serde_json::from_slice(&std::fs::read(self.receipt(sha)).ok()?).ok()?;
        if receipt.schema != RECEIPT_SCHEMA || receipt.engine_revision != self.revision {
            return None;
        }
        let executable = self.executable(sha);
        let bytes = std::fs::read(&executable).ok()?;
        (hex_digest(&bytes) == receipt.executable_sha256).then_some(executable)
    }

    /// Move a finished build into place. The receipt goes last and names the
    /// executable's digest, so an interrupted publish is a miss.
    fn publish(&self, sha: &str, built: &Path, build_secs: f64) -> std::io::Result<()> {
        let receipt = Receipt {
            schema: RECEIPT_SCHEMA.to_owned(),
            engine_revision: self.revision.clone(),
            executable_sha256: hex_digest(&std::fs::read(built)?),
            build_secs,
        };
        std::fs::rename(built, self.executable(sha))?;
        let staged = built.with_extension("json");
        std::fs::write(&staged, serde_json::to_vec_pretty(&receipt)?)?;
        std::fs::rename(staged, self.receipt(sha))
    }

    /// The native game a process running `current_exe`, with native code for
    /// `installed`, should become to play `sha`.
    ///
    /// Never the running executable: it does not carry `sha`, so starting it
    /// again would repeat forever. Such an entry is misfiled and is dropped.
    fn relaunch_target(
        &self,
        sha: &str,
        installed: Option<&str>,
        current_exe: Option<&Path>,
    ) -> Option<PathBuf> {
        if installed == Some(sha) {
            return None;
        }
        let game = self.lookup(sha)?;
        // An unknown executable could be the game itself.
        if !same_file(current_exe?, &game) {
            return Some(game);
        }
        eprintln!(
            "[fn64-shell] native build {} carries code for {}, not this ROM; \
             discarding it and using the dynamic engine",
            game.display(),
            installed.unwrap_or("no ROM")
        );
        if let Err(error) = std::fs::remove_file(self.receipt(sha)) {
            eprintln!("[fn64-shell] cannot discard it: {error}");
        }
        None
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// The cached native game for `rom`, or `None` to run it dynamically.
pub fn native_executable(paths: &ProfilePaths, rom: &Path) -> Option<PathBuf> {
    let cache = Cache {
        root: paths.aot_cache_dir(),
        revision: engine_revision()?.to_owned(),
    };
    let sha = rom_sha256(rom).ok()?;
    cache.relaunch_target(
        &sha,
        crate::native_program::installed().as_deref(),
        std::env::current_exe().ok().as_deref(),
    )
}

/// Where one ROM stands on its way to native code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    /// Playable now on the dynamic engine; no native build yet.
    InstantReady,
    Queued,
    Discovering,
    Compiling,
    Ready,
    Failed(String),
}

impl Phase {
    fn pending(&self) -> bool {
        matches!(self, Self::Queued | Self::Discovering | Self::Compiling)
    }

    pub fn to_ui(&self) -> fn64_ui::couch::NativeStatus<'_> {
        use fn64_ui::couch::NativeStatus;
        match self {
            Self::InstantReady => NativeStatus::InstantReady,
            Self::Queued => NativeStatus::Queued,
            Self::Discovering => NativeStatus::Discovering,
            Self::Compiling => NativeStatus::Compiling,
            Self::Ready => NativeStatus::Ready,
            Self::Failed(reason) => NativeStatus::Failed { reason },
        }
    }
}

#[derive(Deserialize)]
struct EngineManifest {
    revision: String,
    /// Directory of the exact `rustc` that built the engine's libraries.
    toolchain_bin: PathBuf,
}

struct Engine {
    dir: PathBuf,
    toolchain_bin: PathBuf,
}

impl Engine {
    fn open(root: &Path, revision: &str) -> Result<Self, String> {
        const REMEDY: &str = "run scripts/install-desktop-app.sh";
        let dir = root.join(revision);
        let manifest = std::fs::read(dir.join(ENGINE_MANIFEST))
            .map_err(|_| format!("the native engine is not installed: {REMEDY}"))?;
        let manifest: EngineManifest = serde_json::from_slice(&manifest)
            .map_err(|error| format!("unreadable native engine ({error}): {REMEDY}"))?;
        if manifest.revision != revision {
            return Err(format!("the native engine is another revision: {REMEDY}"));
        }
        if !manifest.toolchain_bin.join("rustc").is_file() {
            return Err(format!(
                "the engine's Rust toolchain is gone from {}: {REMEDY}",
                manifest.toolchain_bin.display()
            ));
        }
        Ok(Self {
            dir,
            toolchain_bin: manifest.toolchain_bin,
        })
    }

    fn command(&self, rom: &Path, out: &Path, scratch: &Path, jobs: usize) -> Command {
        // A game being played in another window outranks a background build.
        let mut command = Command::new("/usr/bin/nice");
        command.args(["-n", "10"]).arg(self.dir.join(BUILDER));
        command
            .args(["build-aot-probe", "--host", "shell", "--progress"])
            .args(["--overlays", "dynamic", "--profile", "play-native"])
            .arg("--rom")
            .arg(rom)
            .arg("--probe-artifacts")
            .arg(self.dir.join(HOST_RECORDS))
            .arg("--out")
            .arg(out)
            .current_dir(&self.dir)
            .env("TMPDIR", scratch)
            .env("FN64_RECOMPILE_JOBS", jobs.to_string())
            .env_remove("FN64_BOOT_CAPTURE_RECEIPT");
        let mut path = vec![self.toolchain_bin.clone()];
        path.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
        ));
        if let Ok(path) = std::env::join_paths(path) {
            command.env("PATH", path);
        }
        command
    }
}

/// How many games compile at once: discovery and the final link are each
/// single-threaded, so a few builds overlap well, but each can hold gigabytes.
fn worker_count(cores: usize) -> usize {
    (cores / 4).clamp(2, 4)
}

#[derive(Default)]
struct State {
    phases: HashMap<PathBuf, Phase>,
    queue: VecDeque<PathBuf>,
    /// ROMs being built now, so two copies of one ROM build once.
    building: HashSet<String>,
    /// Process groups of running builders.
    children: HashSet<u32>,
    workers: usize,
    closing: bool,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    notify: Box<dyn Fn() + Send + Sync>,
    cache: Cache,
    engine: Result<Engine, String>,
    worker_limit: usize,
    jobs_per_worker: usize,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("a native build worker panicked")
    }

    fn set_phase(&self, rom: &Path, phase: Phase) {
        self.state().phases.insert(rom.to_path_buf(), phase);
        self.changed.notify_all();
        (self.notify)();
    }

    fn work(&self) {
        loop {
            let rom = {
                let mut state = self.state();
                loop {
                    if state.closing {
                        return;
                    }
                    if let Some(rom) = state.queue.pop_front() {
                        break rom;
                    }
                    state = self
                        .changed
                        .wait(state)
                        .expect("a native build worker panicked");
                }
            };
            let phase = match self.build(&rom) {
                Ok(()) => Phase::Ready,
                Err(reason) => Phase::Failed(reason),
            };
            // A build killed by shutdown is unfinished, not failed.
            if self.state().closing {
                return;
            }
            if let Phase::Failed(reason) = &phase {
                eprintln!(
                    "[fn64-shell] native build of {} failed: {reason}",
                    rom.display()
                );
            }
            self.set_phase(&rom, phase);
        }
    }

    fn build(&self, rom: &Path) -> Result<(), String> {
        let engine = self.engine.as_ref().map_err(Clone::clone)?;
        self.set_phase(rom, Phase::Discovering);
        let image = RomImage::read(rom)?;
        let sha = &image.sha256;
        {
            let mut state = self.state();
            while state.building.contains(sha) && !state.closing {
                state = self
                    .changed
                    .wait(state)
                    .expect("a native build worker panicked");
            }
            state.building.insert(sha.clone());
        }
        let result = if self.cache.lookup(sha).is_some() {
            Ok(())
        } else {
            self.compile(engine, rom, &image)
        };
        self.state().building.remove(sha);
        self.changed.notify_all();
        result
    }

    fn compile(&self, engine: &Engine, rom: &Path, image: &RomImage) -> Result<(), String> {
        let io = |what: &'static str| move |error: std::io::Error| format!("{what}: {error}");
        let scratch = self.cache.root.join("scratch");
        private_dir(&scratch).map_err(io("cannot create the build scratch folder"))?;
        let sha = &image.sha256;
        let dir = self.cache.dir(sha);
        private_dir(&dir).map_err(io("cannot create the native cache folder"))?;
        let staging = Staging::create(&dir).map_err(io("cannot create a staging folder"))?;
        let out = staging.0.join("game");
        let staged_rom = staging.0.join("rom.z64");
        std::fs::write(&staged_rom, &image.bytes).map_err(io("cannot stage the ROM"))?;
        let log = dir.join("build.log");
        let stderr = std::fs::File::create(&log).map_err(io("cannot create the build log"))?;

        let mut command = engine.command(&staged_rom, &out, &scratch, self.jobs_per_worker);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(stderr);
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut child = {
            // Spawned under the lock, so shutdown sees every child or none.
            let mut state = self.state();
            if state.closing {
                return Err("stopped".to_owned());
            }
            let child = command
                .spawn()
                .map_err(io("cannot start the native compiler"))?;
            state.children.insert(child.id());
            child
        };
        let stdout = child.stdout.take().expect("the builder's stdout is piped");
        let mut last = None;
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            match BuildLine::parse(&line) {
                Some(BuildLine::Compiling) => self.set_phase(rom, Phase::Compiling),
                Some(BuildLine::Finished(record)) => last = Some(record),
                None => {}
            }
        }
        // Deregistered before the wait reaps the pid: a reaped pid may be reused.
        self.state().children.remove(&child.id());
        let status = child.wait().map_err(io("lost the native compiler"))?;
        match last {
            Some(BuildRecord::Built {
                rom_sha256,
                build_secs,
            }) if status.success() => {
                if rom_sha256 != *sha {
                    return Err(format!(
                        "the compiler built {rom_sha256}, not this ROM ({sha})"
                    ));
                }
                self.cache
                    .publish(sha, &out, build_secs)
                    .map_err(io("cannot store the native game"))?;
                println!(
                    "[fn64-shell] compiled {} natively in {build_secs:.1}s",
                    rom.display()
                );
                Ok(())
            }
            Some(BuildRecord::Refused { reason }) => {
                Err(format!("not supported yet ({})", reason.replace('_', " ")))
            }
            _ => Err(format!("compiler error, see {}", log.display())),
        }
    }
}

#[derive(Debug, PartialEq)]
enum BuildRecord {
    Built { rom_sha256: String, build_secs: f64 },
    Refused { reason: String },
    Error,
}

#[derive(Debug, PartialEq)]
enum BuildLine {
    Compiling,
    Finished(BuildRecord),
}

impl BuildLine {
    /// One stdout line of `build-aot-probe --progress`.
    fn parse(line: &str) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_str(line).ok()?;
        match value["schema"].as_str()? {
            "fn64.aot-probe.stage.v1" => (value["stage"] == "compiling").then_some(Self::Compiling),
            "fn64.aot-probe.build.v1" => Some(Self::Finished(match value["status"].as_str()? {
                "built" => BuildRecord::Built {
                    rom_sha256: value["rom_sha256"].as_str()?.to_owned(),
                    build_secs: value["build_secs"].as_f64()?,
                },
                "refused" => BuildRecord::Refused {
                    reason: value["refusal"]["reason"].as_str()?.to_owned(),
                },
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
            ".build-{}-{}",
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

fn private_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

/// A bounded pool of native builds plus the known phase of each ROM.
///
/// Dropping it, or calling [`Self::shutdown`], kills running builds: the
/// caller is about to replace the process with a game that wants the CPU.
pub struct AotManager {
    shared: Arc<Shared>,
}

impl AotManager {
    /// `notify` runs on a worker thread whenever a phase changes.
    pub fn new(paths: &ProfilePaths, notify: impl Fn() + Send + Sync + 'static) -> Self {
        let revision = engine_revision().unwrap_or_default();
        let engine = if !cfg!(unix) {
            // The builder runs under `nice` in a process group of its own, and
            // links with a toolchain this system does not come with.
            Err("this system plays games on the instant engine only".to_owned())
        } else if revision.is_empty() {
            Err("this build has no native engine: run scripts/install-desktop-app.sh".to_owned())
        } else {
            Engine::open(&paths.aot_engine_dir(), revision)
        };
        Self::with_engine(paths.aot_cache_dir(), revision, engine, notify)
    }

    fn with_engine(
        cache_root: PathBuf,
        revision: &str,
        engine: Result<Engine, String>,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let cores = std::thread::available_parallelism().map_or(4, usize::from);
        let worker_limit = worker_count(cores);
        Self {
            shared: Arc::new(Shared {
                state: Mutex::default(),
                changed: Condvar::new(),
                notify: Box::new(notify),
                cache: Cache {
                    root: cache_root,
                    revision: revision.to_owned(),
                },
                engine,
                worker_limit,
                jobs_per_worker: (cores / worker_limit).max(1),
            }),
        }
    }

    /// Why nothing can be compiled, if so.
    pub fn unavailable(&self) -> Option<&str> {
        self.shared.engine.as_ref().err().map(String::as_str)
    }

    /// Learn, off this thread, which of `roms` already have native builds.
    pub fn scan(&self, roms: impl IntoIterator<Item = PathBuf>) {
        if self.unavailable().is_some() {
            return;
        }
        let roms: Vec<PathBuf> = {
            let state = self.shared.state();
            roms.into_iter()
                .filter(|rom| !state.phases.contains_key(rom))
                .collect()
        };
        let shared = Arc::clone(&self.shared);
        let scan = move || {
            for rom in roms {
                if shared.state().closing {
                    return;
                }
                let phase = match rom_sha256(&rom) {
                    Ok(sha) if shared.cache.lookup(&sha).is_some() => Phase::Ready,
                    Ok(_) => Phase::InstantReady,
                    Err(reason) => Phase::Failed(reason),
                };
                // Enqueued meanwhile: the worker's phase is newer.
                shared.state().phases.entry(rom).or_insert(phase);
                (shared.notify)();
            }
        };
        if let Err(error) = std::thread::Builder::new()
            .name("fn64-aot-scan".into())
            .spawn(scan)
        {
            eprintln!("[fn64-shell] cannot look for native builds: {error}");
        }
    }

    /// Queue ROMs that are neither native nor already on their way. A failed
    /// ROM is retried.
    pub fn enqueue(&self, roms: impl IntoIterator<Item = PathBuf>) {
        if self.unavailable().is_some() {
            return;
        }
        let mut state = self.shared.state();
        for rom in roms {
            let phase = state.phases.get(&rom);
            if phase.is_some_and(|phase| phase.pending() || *phase == Phase::Ready) {
                continue;
            }
            state.phases.insert(rom.clone(), Phase::Queued);
            state.queue.push_back(rom);
        }
        let wanted = state.queue.len().min(self.shared.worker_limit);
        while state.workers < wanted {
            let shared = Arc::clone(&self.shared);
            if let Err(error) = std::thread::Builder::new()
                .name("fn64-aot-build".into())
                .spawn(move || {
                    shared.work();
                    shared.state().workers -= 1;
                    shared.changed.notify_all();
                })
            {
                eprintln!("[fn64-shell] cannot start a native build worker: {error}");
                break;
            }
            state.workers += 1;
        }
        drop(state);
        self.shared.changed.notify_all();
        (self.shared.notify)();
    }

    pub fn phase(&self, rom: &Path) -> Option<Phase> {
        self.shared.state().phases.get(rom).cloned()
    }

    /// Kill running builds and return every ROM still waiting for one.
    pub fn shutdown(&self) -> Vec<PathBuf> {
        let mut state = self.shared.state();
        state.closing = true;
        #[cfg(unix)]
        for &group in &state.children {
            // SAFETY: kill(2) takes no pointers. The builder leads this group
            // and is unreaped while registered, so the id cannot be reused.
            unsafe {
                libc::kill(-(group as libc::pid_t), libc::SIGKILL);
            }
        }
        let mut unfinished: Vec<PathBuf> = state
            .phases
            .iter()
            .filter(|(_, phase)| phase.pending())
            .map(|(rom, _)| rom.clone())
            .collect();
        unfinished.sort();
        self.shared.changed.notify_all();
        // Let workers remove their staging folders before the caller execs.
        let _ = self
            .shared
            .changed
            .wait_timeout_while(state, SHUTDOWN_GRACE, |state| state.workers > 0);
        unfinished
    }
}

impl Drop for AotManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::Instant;

    const REVISION: &str = "0123abcd";

    struct Bench {
        dir: tempfile::TempDir,
        _forks: std::sync::RwLockReadGuard<'static, ()>,
    }

    impl Bench {
        /// An engine whose builder is `script`; `$ROM` is its input, `$SHA` that
        /// file's digest and `$OUT` the requested output.
        fn new(script: &str) -> Self {
            let bench = Self {
                dir: tempfile::tempdir().unwrap(),
                _forks: crate::hold_test_forks(),
            };
            let builder = bench.engine_dir().join(BUILDER);
            std::fs::create_dir_all(bench.engine_dir()).unwrap();
            let text = format!(
                "#!/bin/sh\nwhile [ $# -gt 0 ]; do\n\
                 [ \"$1\" = --out ] && OUT=$2; [ \"$1\" = --rom ] && ROM=$2; shift; done\n\
                 SHA=$(shasum -a 256 \"$ROM\" | cut -c1-64)\nB={}\n{script}\n",
                bench.dir.path().display()
            );
            std::fs::write(&builder, text).unwrap();
            std::fs::set_permissions(&builder, std::fs::Permissions::from_mode(0o755)).unwrap();
            bench
        }

        fn engine_dir(&self) -> PathBuf {
            self.dir.path().join("engine")
        }

        fn cache(&self, revision: &str) -> Cache {
            Cache {
                root: self.dir.path().join("cache"),
                revision: revision.to_owned(),
            }
        }

        fn manager(&self) -> AotManager {
            let engine = Engine {
                dir: self.engine_dir(),
                toolchain_bin: PathBuf::from("/usr/bin"),
            };
            AotManager::with_engine(self.cache(REVISION).root, REVISION, Ok(engine), || {})
        }

        fn rom(&self, name: &str, fill: u8) -> PathBuf {
            let mut image = vec![fill; 0x2000];
            image[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
            let path = self.dir.path().join(name);
            std::fs::write(&path, image).unwrap();
            path
        }

        fn count(&self, file: &str) -> usize {
            std::fs::read_to_string(self.dir.path().join(file))
                .map_or(0, |text| text.lines().count())
        }
    }

    fn until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < deadline, "timed out: {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    const BUILT: &str = r#"echo "{\"schema\":\"fn64.aot-probe.build.v1\",\"status\":\"built\",\"rom_sha256\":\"$SHA\",\"build_secs\":1.5}""#;

    #[test]
    fn a_build_publishes_one_native_game_that_later_managers_find() {
        let bench = Bench::new(&format!(
            "echo x >> $B/runs\n\
             echo '{{\"schema\":\"fn64.aot-probe.stage.v1\",\"stage\":\"compiling\"}}'\n\
             while [ ! -e $B/go ]; do sleep 0.01; done\n\
             echo native > $OUT\n{BUILT}"
        ));
        let rom = bench.rom("a.z64", 1);
        let twin = bench.rom("copy of a.z64", 1);
        let sha = rom_sha256(&rom).unwrap();
        let manager = bench.manager();
        manager.enqueue([rom.clone(), twin.clone(), rom.clone()]);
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
                name.to_string_lossy().starts_with(".build-")
            })
            .count();
        assert_eq!(leftovers, 0);

        let next = bench.manager();
        next.scan([rom.clone()]);
        until("scan", || next.phase(&rom) == Some(Phase::Ready));
        std::fs::write(&game, "truncated").unwrap();
        assert_eq!(cache.lookup(&sha), None, "a damaged game is a miss");
    }

    #[test]
    fn a_rom_replaced_during_its_build_does_not_change_what_is_published() {
        let bench = Bench::new(&format!(
            "touch $B/started\nwhile [ ! -e $B/go ]; do sleep 0.01; done\n\
             SHA=$(shasum -a 256 \"$ROM\" | cut -c1-64)\necho $SHA > $OUT\n{BUILT}"
        ));
        let rom = bench.rom("a.z64", 1);
        let original = rom_sha256(&rom).unwrap();
        let manager = bench.manager();
        manager.enqueue([rom.clone()]);
        until("builder start", || {
            bench.dir.path().join("started").exists()
        });
        bench.rom("a.z64", 2);
        let replacement = rom_sha256(&rom).unwrap();
        std::fs::write(bench.dir.path().join("go"), "").unwrap();
        until("ready", || manager.phase(&rom) == Some(Phase::Ready));

        let cache = bench.cache(REVISION);
        let game = cache.lookup(&original).expect("published");
        assert_eq!(std::fs::read_to_string(game).unwrap().trim(), original);
        assert_eq!(cache.lookup(&replacement), None);
    }

    #[test]
    fn a_build_of_another_rom_is_not_published() {
        let bench = Bench::new(&format!("echo native > $OUT\nSHA=beef\n{BUILT}"));
        let rom = bench.rom("a.z64", 1);
        let manager = bench.manager();
        manager.enqueue([rom.clone()]);
        until("failure", || {
            matches!(manager.phase(&rom), Some(Phase::Failed(_)))
        });
        let sha = rom_sha256(&rom).unwrap();
        assert_eq!(bench.cache(REVISION).lookup(&sha), None);
    }

    #[test]
    fn a_misfiled_native_game_is_started_at_most_once() {
        let bench = Bench::new("");
        let cache = bench.cache(REVISION);
        let publish = |sha: &str| {
            private_dir(&cache.dir(sha)).unwrap();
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

        let target = |installed, exe| cache.relaunch_target(wanted, installed, exe);
        assert_eq!(target(None, Some(&app)), Some(game.clone()));
        assert_eq!(target(Some(other), Some(&other_game)), Some(game.clone()));
        assert_eq!(target(Some(wanted), Some(&game)), None);
        assert_eq!(target(Some(other), None), None, "it may be the game itself");
        assert_eq!(cache.lookup(wanted), Some(game.clone()));

        // The app started `game`, which turns out to carry `other`'s code. It
        // may have been started through a link.
        let link = bench.dir.path().join("link");
        std::os::unix::fs::symlink(&game, &link).unwrap();
        assert_eq!(target(Some(other), Some(&link)), None);
        assert_eq!(cache.lookup(wanted), None, "a later build can replace it");
        assert_eq!(target(None, Some(&app)), None);
        assert_eq!(cache.lookup(other), Some(other_game));
    }

    #[test]
    fn refusals_and_crashes_fail_with_a_reason_and_can_be_retried() {
        let bench = Bench::new(&format!(
            "if [ -e $B/ok ]; then echo native > $OUT; {BUILT}; exit 0; fi\n\
             if [ -e $B/crash ]; then echo boom >&2; exit 3; fi\n\
             echo '{{\"schema\":\"fn64.aot-probe.build.v1\",\"status\":\"refused\",\
             \"refusal\":{{\"reason\":\"discovery_rejected\"}}}}'\nexit 1"
        ));
        let rom = bench.rom("a.z64", 1);
        let manager = bench.manager();
        let fail = || {
            manager.enqueue([rom.clone()]);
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
        manager.enqueue([rom.clone()]);
        until("retry", || manager.phase(&rom) == Some(Phase::Ready));
    }

    #[test]
    fn the_pool_is_bounded_and_shutdown_kills_builds_and_returns_the_rest() {
        // The builder's own child must die too, or a compile outlives its UI.
        let bench = Bench::new("echo $$ >> $B/started\nsleep 600 &\necho $! >> $B/started\nwait");
        let roms: Vec<PathBuf> = (0..8).map(|n| bench.rom(&format!("{n}.z64"), n)).collect();
        let manager = bench.manager();
        let limit = manager.shared.worker_limit;
        assert!((2..=4).contains(&limit));
        manager.enqueue(roms.clone());
        until("full pool", || bench.count("started") == 2 * limit);
        let queued = roms
            .iter()
            .filter(|rom| manager.phase(rom) == Some(Phase::Queued))
            .count();
        assert_eq!(queued, roms.len() - limit);

        assert_eq!(manager.shutdown(), roms, "every unfinished ROM is returned");
        let pids = std::fs::read_to_string(bench.dir.path().join("started")).unwrap();
        until("builders dead", || {
            pids.lines().all(|pid| {
                let status = Command::new("/bin/kill")
                    .args(["-0", pid])
                    .stderr(Stdio::null())
                    .status();
                !status.unwrap().success()
            })
        });
        assert_eq!(bench.count("started"), 2 * limit, "nothing else started");
    }

    #[test]
    fn a_missing_engine_says_how_to_install_it() {
        let bench = Bench::new("");
        let error = Engine::open(bench.dir.path(), "absent").err().unwrap();
        assert!(error.contains("scripts/install-desktop-app.sh"), "{error}");
        let manager = AotManager::with_engine(
            bench.cache(REVISION).root,
            REVISION,
            Err(error.clone()),
            || {},
        );
        let rom = bench.rom("a.z64", 1);
        manager.enqueue([rom.clone()]);
        manager.scan([rom.clone()]);
        assert_eq!(manager.unavailable(), Some(error.as_str()));
        assert_eq!(manager.phase(&rom), None);
    }

    #[test]
    fn worker_count_stays_between_two_and_four() {
        assert_eq!([1, 8, 12, 15, 64].map(worker_count), [2, 2, 3, 3, 4]);
    }
}
